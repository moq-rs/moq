//! What the handles of an application and the driver share.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker, ready};
use std::time::Instant;

use bytes::Bytes;
use moqp::{
    Command, ControlMessage, DataStreamId, Event, FlowControlState, Goaway, MoQPublishError,
    RequestError, RequestErrorCode, RequestId, RequestUpdate, ResetStreamErrorCode,
    SessionCloseErrorCode, Setup, Timed, TrackData, TrackItem, TrackNamespace, TransportAction,
    TransportInput, Version,
};
use sansio::Protocol;

use super::events::Events;
use super::relay_session::SessionOutput;
use super::reports::{Report, Reports};
use super::wakes::{Signals, Wakes};
use crate::{Error, TransportError};
use crate::{MoQUri, Runtime};

/// The session of the core, and who waits for what.
pub(crate) struct MoQSessionRef {
    pub(crate) runtime: Arc<dyn Runtime>,
    pub(super) signals: Signals,
    /// Never locked during a system call or an `await`, or while a task is woken.
    state: Mutex<State>,
}

/// Every handle prints this, and the state is long.
impl fmt::Debug for MoQSessionRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MoQSessionRef").finish_non_exhaustive()
    }
}

impl MoQSessionRef {
    /// `max_items`: see `Config::subscription_receive`.
    pub(crate) fn new(runtime: Arc<dyn Runtime>, max_items: usize) -> Self {
        let state = Mutex::new(State::new(runtime.now(), max_items));
        Self {
            runtime,
            signals: Signals::default(),
            state,
        }
    }

    /// Do not wait in `action`, and do not drop a handle there: that locks it again.
    pub(crate) fn with<T>(&self, action: impl FnOnce(&mut State) -> T) -> T {
        let now = self.runtime.now();
        // Only a panic of the application can poison it: one in `MoQSession::with`. That
        // must not take the connection down.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.now = state.now.max(now);
        let result = action(&mut state);
        let wakes = std::mem::take(&mut state.wakes);
        drop(state);
        wakes.run(&self.signals);
        result
    }

    /// Whether somebody has the lock in this moment.
    #[cfg(test)]
    pub(crate) fn is_locked(&self) -> bool {
        matches!(
            self.state.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// Rechecks the session state whenever the signal fires.
    pub(super) async fn wait<T>(
        &self,
        signal: &event_listener::Event,
        mut look: impl FnMut(&mut State) -> Poll<T>,
    ) -> T {
        loop {
            // Listen before checking state so a change before the await cannot be missed.
            event_listener::listener!(signal => notified);
            if let Poll::Ready(result) = self.with(&mut look) {
                return result;
            }
            notified.await;
        }
    }
}

/// Every handle of the application has one. When the last one goes, the session ends.
#[derive(Debug)]
pub(crate) struct Handle(Arc<MoQSessionRef>);

impl Handle {
    pub(crate) fn new(inner: Arc<MoQSessionRef>) -> Self {
        inner.with(|state| state.handles += 1);
        Self(inner)
    }
}

impl std::ops::Deref for Handle {
    type Target = MoQSessionRef;

    fn deref(&self) -> &MoQSessionRef {
        &self.0
    }
}

impl Clone for Handle {
    fn clone(&self) -> Self {
        Self::new(self.0.clone())
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.with(|state| {
            state.handles -= 1;
            if state.handles == 0 {
                // What was written still goes out.
                let _ = state.command(Command::Drain);
                state.wake_driver();
            }
        });
    }
}

#[derive(Debug)]
pub(crate) struct State {
    now: Instant,
    wakes: Wakes,
    /// `None`: the handshake is not through, or the driver has seen the end.
    core: Option<moqp::MoQSession>,
    /// From the peer. Then the session has begun.
    setup: Option<Arc<Setup>>,
    /// That a client wants, if the transport knows it.
    uri: Option<MoQUri>,
    pub(super) handles: usize,
    /// Those of `MoQSession`. Without one, nobody can answer new requests.
    pub(super) sessions: usize,
    next_request_id: u64,
    next_data_stream_id: u64,
    max_items: usize,

    /// Of the peer. Nobody has fetched them yet.
    requests: VecDeque<(RequestId, ControlMessage)>,
    pub(super) events: Events,
    /// Our requests and updates that wait for an answer.
    pub(crate) answers: BTreeMap<RequestId, Answer>,
    /// Those with a handle.
    pub(crate) tracks: BTreeMap<RequestId, Track>,
    pub(crate) writers: BTreeMap<(RequestId, DataStreamId), Writer>,

    /// Why the connection was lost.
    lost: Option<TransportError>,
    /// Set once. Everybody who waits, or comes later, gets it.
    end: Option<Error>,
    /// The peer has been told, or cannot be.
    is_told: bool,

    /// Set when it sleeps.
    driver: Option<Waker>,
    has_beginners: bool,
    /// Of a `MoQRelaySession`: there are no handles, and all goes there.
    raw: Option<Raw>,
}

/// For the reader of a `MoQRelaySession`.
#[derive(Debug, Default)]
struct Raw {
    /// As long as the session goes on, only one, and the rest waits in the core.
    next: VecDeque<SessionOutput>,
    has_room: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Answer {
    message: Option<ControlMessage>,
    waker: Option<Waker>,
    /// Nobody waits any more, but it still comes.
    is_abandoned: bool,
    /// Of an update: the request, and its prefix from the answer on.
    new_prefix: Option<(RequestId, TrackNamespace)>,
}

/// Any request with a handle, on either side.
#[derive(Debug, Default)]
pub(crate) struct Track {
    /// We fetch it. Then it ends with its only stream.
    is_fetch: bool,
    items: VecDeque<TrackItem>,
    pub(crate) bytes: usize,
    /// The core keeps the rest.
    pub(crate) is_blocked: bool,
    /// The application has got the last item, or has sent the only stream of a FETCH.
    is_done: bool,
    reader: Option<Waker>,

    /// From the peer.
    updates: VecDeque<(RequestId, RequestUpdate)>,
    update_reader: Option<Waker>,
    /// The peer has ended the request.
    cancelled: Option<ResetStreamErrorCode>,
    /// It has done so in good order, which only requests about namespaces have.
    is_finished: bool,
    /// Of a SUBSCRIBE_NAMESPACE or a SUBSCRIBE_TRACKS of ours.
    reports: Reports,
    /// Waits for room to begin a stream.
    beginner: Option<Waker>,
}

/// A stream that we write.
#[derive(Debug, Default)]
pub(crate) struct Writer {
    kind: StreamKind,
    is_unblocked: bool,
    /// Payload that we have accepted, but not the core. Its header has gone already. The next
    /// write waits until this is gone too.
    pub(crate) pending: Option<Bytes>,
    /// Of the object that was begun: what nobody has written yet.
    missing_payload: u64,
    /// The end follows `pending`. The application knows this stream no more.
    fin: bool,
    cancelled: Option<ResetStreamErrorCode>,
    waker: Option<Waker>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum StreamKind {
    #[default]
    Subgroup,
    Fill,
    /// The only stream of its request.
    Fetch,
}

impl StreamKind {
    fn of(begin: &TrackItem) -> Self {
        match begin {
            TrackItem::BeginFill { .. } => Self::Fill,
            TrackItem::BeginFetch { .. } => Self::Fetch,
            _ => Self::Subgroup,
        }
    }

    fn end(self, data_stream_id: DataStreamId) -> TrackItem {
        match self {
            Self::Subgroup => TrackItem::EndOfSubgroup { data_stream_id },
            Self::Fill | Self::Fetch => TrackItem::EndOfFetch { data_stream_id },
        }
    }
}

/// Requests of ours begin here. Those below are free for `MoQSession::with`.
const FIRST_REQUEST_ID: u64 = 1 << 63;

/// `false`: it was made in `MoQSession::with`, so its events go to `next_event`. A handle
/// that is gone needs none.
fn has_handle(request_id: RequestId) -> bool {
    !matches!(request_id, RequestId::Local(id) if id < FIRST_REQUEST_ID)
}

fn is_too_far_behind(error: &Error) -> bool {
    let too_far_behind = MoQPublishError::TooFarBehind;
    matches!(error, Error::Api(moqp::Error::MoQPublishError(error)) if *error == too_far_behind)
}

impl Track {
    fn waiting(&mut self) -> [&mut Option<Waker>; 3] {
        [
            &mut self.reader,
            &mut self.update_reader,
            &mut self.beginner,
        ]
    }

    fn with_prefix(prefix: &TrackNamespace) -> Self {
        Self {
            reports: Reports::new(prefix.clone()),
            ..Self::default()
        }
    }
}

impl State {
    fn new(now: Instant, max_items: usize) -> Self {
        Self {
            now,
            wakes: Wakes::default(),
            core: None,
            setup: None,
            uri: None,
            handles: 0,
            sessions: 1,
            next_request_id: FIRST_REQUEST_ID,
            next_data_stream_id: 0,
            max_items,
            requests: VecDeque::new(),
            events: Events::default(),
            answers: BTreeMap::new(),
            tracks: BTreeMap::new(),
            writers: BTreeMap::new(),
            lost: None,
            end: None,
            is_told: false,
            driver: None,
            has_beginners: false,
            raw: None,
        }
    }

    pub(crate) fn now(&self) -> Instant {
        self.now
    }

    fn wake_driver(&mut self) {
        self.wakes.wake(&mut self.driver);
    }

    // --- What is removed can still have the waker of a future that is gone.

    fn remove_track(&mut self, request_id: RequestId) {
        if let Some(mut track) = self.tracks.remove(&request_id) {
            for waker in track.waiting() {
                self.wakes.retire(waker.take());
            }
        }
    }

    fn remove_answer(&mut self, request_id: RequestId) {
        let answer = self.answers.remove(&request_id);
        self.wakes.retire(answer.and_then(|answer| answer.waker));
    }

    fn remove_writer(&mut self, key: (RequestId, DataStreamId)) {
        let writer = self.writers.remove(&key);
        self.wakes.retire(writer.and_then(|writer| writer.waker));
    }

    // --- To the core

    /// Every call goes through here, so that nothing stays in the core that somebody
    /// waits for.
    pub(super) fn call<T>(
        &mut self,
        action: impl FnOnce(&mut moqp::MoQSession, Instant) -> Result<T, moqp::Error>,
    ) -> Result<T, Error> {
        if let Some(end) = &self.end {
            return Err(end.clone());
        }
        let Some(core) = &mut self.core else {
            let error = MoQPublishError::ApiError("the session has not begun");
            return Err(Error::Api(error.into()));
        };
        let result = action(core, self.now);
        self.sort();
        self.wake_driver();
        result.map_err(Error::Api)
    }

    pub(super) fn command(&mut self, command: Command) -> Result<(), Error> {
        self.call(|core, now| core.handle_event(Timed::new(now, command)))
    }

    /// For one request.
    pub(super) fn goaway(&mut self, request_id: RequestId, goaway: Goaway) -> Result<(), Error> {
        self.command(Command::Control {
            request_id,
            message: ControlMessage::Goaway(goaway),
        })
    }

    fn write(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        let data = TrackData::new(request_id, item);
        self.call(|core, now| core.handle_write(Timed::new(now, data)))
    }

    // --- From the core

    /// Gives everybody what they wait for. Events come first, so that an answer is there
    /// before the data that follows it.
    fn sort(&mut self) {
        while let Some(core) = &mut self.core {
            // Behind the rest comes the end, for which others wait than those who read this.
            if self.raw.as_ref().is_some_and(|raw| !raw.next.is_empty()) && !core.is_closed() {
                break;
            }
            if let Some(event) = core.poll_event() {
                match (&mut self.raw, event.message) {
                    // These two are for the whole session.
                    (_, event @ (Event::Setup(_) | Event::Closed { .. })) => self.on_event(event),
                    (Some(raw), event) => raw.next.push_back(SessionOutput::Event(event)),
                    (None, event) => self.on_event(event),
                }
            } else if let Some(data) = core.poll_read() {
                match &mut self.raw {
                    Some(raw) => raw.next.push_back(SessionOutput::Data(data.message)),
                    None => self.on_data(data.message),
                }
            } else {
                break;
            }
        }
        if self.raw.as_ref().is_some_and(|raw| !raw.next.is_empty()) {
            self.wakes.event_received = true;
        }
    }

    // --- For a `MoQRelaySession`

    pub(crate) fn set_raw(&mut self) {
        self.raw = Some(Raw::default());
    }

    pub(super) fn take_output(&mut self) -> Option<SessionOutput> {
        let raw = self.raw.as_mut()?;
        let Some(next) = raw.next.pop_front() else {
            let has_room = std::mem::take(&mut raw.has_room);
            return has_room.then_some(SessionOutput::HasRoom);
        };
        self.sort();
        self.wake_driver(); // The peer may have waited for room.
        Some(next)
    }

    /// See `Signals::event_received`.
    pub(super) fn poll_output(&mut self) -> Poll<Result<Option<SessionOutput>, Error>> {
        match self.take_output() {
            Some(output) => Poll::Ready(Ok(Some(output))),
            None => self.poll_no_more(),
        }
    }

    pub(super) fn write_raw(&mut self, data: TrackData) -> Result<(), Error> {
        let is_begin = matches!(
            data.item,
            TrackItem::BeginSubgroup { .. }
                | TrackItem::BeginFill { .. }
                | TrackItem::BeginFetch { .. }
        );
        let result = self.write(data.request_id, data.item);
        // For the rest, there is an event.
        if is_begin && result.as_ref().is_err_and(is_too_far_behind) {
            self.has_beginners = true;
        }
        result
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::Setup(mut setup) => {
                // The core has refused them in SETUP if the transport has them.
                if let Some(uri) = &self.uri {
                    setup.path = Some(uri.path().to_owned());
                    setup.authority = Some(uri.authority().to_owned());
                }
                self.setup = Some(Arc::new(setup));
                self.wakes.phase_changed = true;
            }
            Event::Control {
                request_id,
                message,
            } => self.on_control(request_id, message),
            Event::Cancel { request_id, code } => self.on_cancel(request_id, code),
            Event::FlowControl {
                request_id,
                data_stream_id,
                state,
            } if has_handle(request_id) => {
                let key = (request_id, data_stream_id);
                let is_unblocked = state == FlowControlState::Unblocked;
                if let Some(writer) = self.writers.get_mut(&key) {
                    writer.is_unblocked = is_unblocked;
                    if is_unblocked {
                        self.wakes.wake(&mut writer.waker);
                        self.flush(key);
                    }
                }
            }
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                code,
            } if has_handle(request_id) => self.cancel_writer((request_id, data_stream_id), code),
            Event::Closed { code, by_peer } => {
                let closed = Error::Closed { code, by_peer };
                self.finish(self.lost.clone().map_or(closed, Error::Transport));
            }
            event => self.report(event),
        }
    }

    /// For `next_event`.
    fn report(&mut self, event: Event) {
        self.events.push(event);
        self.wakes.event_received = true;
    }

    fn on_control(&mut self, request_id: RequestId, message: ControlMessage) {
        match message {
            ControlMessage::Subscribe(_)
            | ControlMessage::Publish(_)
            | ControlMessage::Fetch(_)
            | ControlMessage::TrackStatus(_)
            | ControlMessage::PublishNamespace(_)
            | ControlMessage::SubscribeNamespace(_)
            | ControlMessage::SubscribeTracks(_) => {
                self.tracks.insert(request_id, Track::default());
                self.requests.push_back((request_id, message));
                self.wakes.request_received = true;
                self.refuse_if_alone();
            }
            ControlMessage::RequestUpdate(update) if has_handle(update.existing_request_id) => {
                if let Some(track) = self.tracks.get_mut(&update.existing_request_id) {
                    track.updates.push_back((request_id, update));
                    self.wakes.wake(&mut track.update_reader);
                }
            }
            ControlMessage::RequestUpdate(_) => self.report(Event::Control {
                request_id,
                message,
            }),
            ControlMessage::Namespace(_)
            | ControlMessage::NamespaceDone(_)
            | ControlMessage::PublishBlocked(_)
                if has_handle(request_id) =>
            {
                if let Some(track) = self.tracks.get_mut(&request_id) {
                    match message {
                        ControlMessage::Namespace(namespace) => {
                            track
                                .reports
                                .on_namespace(&namespace.track_namespace_suffix);
                        }
                        ControlMessage::NamespaceDone(done) => {
                            track
                                .reports
                                .on_namespace_done(&done.track_namespace_suffix);
                        }
                        ControlMessage::PublishBlocked(blocked) => {
                            track.reports.on_publish_blocked(
                                &blocked.track_namespace_suffix,
                                blocked.track_name,
                            )
                        }
                        _ => {}
                    }
                    self.wakes.wake(&mut track.reader);
                }
            }
            // Not an answer. If the handle is gone, it does not matter.
            ControlMessage::Goaway(_) | ControlMessage::PublishStateNotify(_) => {
                if !has_handle(request_id) || self.tracks.contains_key(&request_id) {
                    self.report(Event::Control {
                        request_id,
                        message,
                    });
                }
            }
            message => {
                if matches!(message, ControlMessage::RequestUpdateOk(_)) {
                    self.set_prefix(request_id);
                }
                match self.answers.get_mut(&request_id) {
                    Some(answer) if answer.is_abandoned => {
                        self.remove_answer(request_id);
                    }
                    Some(answer) => {
                        answer.message = Some(message);
                        self.wakes.wake(&mut answer.waker);
                    }
                    None if has_handle(request_id) => {}
                    None => self.report(Event::Control {
                        request_id,
                        message,
                    }),
                }
            }
        }
    }

    /// The peer has agreed. This is about what comes after that, so it cannot wait until
    /// somebody looks at the answer.
    fn set_prefix(&mut self, update_id: RequestId) {
        let answer = self.answers.get_mut(&update_id);
        if let Some((request_id, prefix)) = answer.and_then(|answer| answer.new_prefix.take())
            && let Some(track) = self.tracks.get_mut(&request_id)
        {
            track.reports.set_prefix(prefix);
        }
    }

    fn on_cancel(&mut self, request_id: RequestId, code: Option<ResetStreamErrorCode>) {
        let before = self.requests.len();
        self.requests.retain(|(id, _)| *id != request_id);
        if self.requests.len() < before {
            self.remove_track(request_id); // Nobody has seen it.
            return;
        }
        match self.tracks.get_mut(&request_id) {
            Some(track) => {
                track.cancelled = Some(code.unwrap_or(ResetStreamErrorCode::CANCELLED));
                track.is_finished = code.is_none();
                track.updates.clear(); // The core has forgotten them.
                for waker in track.waiting() {
                    self.wakes.wake(waker);
                }
            }
            None if has_handle(request_id) => {}
            None => self.report(Event::Cancel { request_id, code }),
        }
    }

    fn on_data(&mut self, data: TrackData) {
        let TrackData {
            request_id, item, ..
        } = data;
        let Some(track) = self.tracks.get_mut(&request_id) else {
            log::warn!("{request_id:?} has no handle that takes its data: it is cancelled");
            let code = Some(ResetStreamErrorCode::CANCELLED);
            return self.command_quietly(Command::Cancel { request_id, code });
        };
        track.bytes += item.buffered_size();
        track.items.push_back(item);
        self.wakes.wake(&mut track.reader);
        if !track.is_blocked && track.bytes >= self.max_items {
            track.is_blocked = true;
            let state = FlowControlState::Blocked;
            // An error: the request has ended, and only what the core has comes.
            self.command_quietly(Command::FlowControl { request_id, state });
        }
    }

    /// While the core is being sorted. An error means that there is nothing to do.
    fn command_quietly(&mut self, command: Command) {
        let now = self.now;
        if let Some(core) = &mut self.core
            && let Err(error) = core.handle_event(Timed::new(now, command))
        {
            log::trace!("{error}");
        }
    }

    // --- Requests of the peer

    /// Nobody can fetch them without a `MoQSession`.
    fn refuse_if_alone(&mut self) {
        while self.sessions == 0
            && let Some((request_id, message)) = self.requests.pop_front()
        {
            self.remove_track(request_id);
            let error = refusal(&message);
            self.command_quietly(Command::Control {
                request_id,
                message: ControlMessage::RequestError(error),
            });
        }
    }

    pub(super) fn drop_session(&mut self) {
        self.sessions -= 1;
        // From now on, the rest is refused as in any other session.
        for output in self.raw.take().into_iter().flat_map(|raw| raw.next) {
            match output {
                SessionOutput::Event(event) => self.on_event(event),
                SessionOutput::Data(data) => self.on_data(data),
                SessionOutput::HasRoom => {}
            }
        }
        self.refuse_if_alone();
        self.sort();
        self.wake_driver();
    }

    /// See `Signals::request_received`.
    pub(super) fn poll_request(
        &mut self,
    ) -> Poll<Result<Option<(RequestId, ControlMessage)>, Error>> {
        if let Some((request_id, message)) = self.requests.pop_front() {
            return Poll::Ready(Ok(Some((request_id, message))));
        }
        self.poll_no_more()
    }

    /// For those who wait for one thing after the other: `None` if the session has ended
    /// in good order.
    fn poll_no_more<T>(&self) -> Poll<Result<Option<T>, Error>> {
        match &self.end {
            None => Poll::Pending,
            Some(end) if end.is_no_error() => Poll::Ready(Ok(None)),
            Some(end) => Poll::Ready(Err(end.clone())),
        }
    }

    /// It does not matter if the peer has cancelled the request: whoever has the track
    /// learns that next.
    pub(super) fn answer(&mut self, request_id: RequestId, command: Command) -> Result<(), Error> {
        let track = self.tracks.get(&request_id);
        if track.is_some_and(|track| track.cancelled.is_some()) {
            return Ok(());
        }
        self.command(command)
    }

    /// See `Signals::event_received`.
    pub(super) fn poll_event(&mut self) -> Poll<Result<Option<Event>, Error>> {
        if let Some(event) = self.events.pop() {
            return Poll::Ready(Ok(Some(event)));
        }
        self.poll_no_more()
    }

    // --- Requests of ours

    /// Sends a request or an update, which then waits for its answer.
    pub(super) fn request(&mut self, message: ControlMessage) -> Result<RequestId, Error> {
        let mut answer = Answer::default();
        let track = match &message {
            ControlMessage::Subscribe(_)
            | ControlMessage::Publish(_)
            | ControlMessage::PublishNamespace(_) => Some(Track::default()),
            ControlMessage::Fetch(_) => Some(Track {
                is_fetch: true,
                ..Track::default()
            }),
            ControlMessage::SubscribeNamespace(subscribe) => {
                Some(Track::with_prefix(&subscribe.track_namespace_prefix))
            }
            ControlMessage::SubscribeTracks(subscribe) => {
                Some(Track::with_prefix(&subscribe.track_namespace_prefix))
            }
            ControlMessage::RequestUpdate(update) => {
                let prefix = update.params.track_namespace_prefix.clone();
                answer.new_prefix = prefix.map(|prefix| (update.existing_request_id, prefix));
                None
            }
            _ => None,
        };
        let request_id = RequestId::Local(self.next_request_id);
        self.next_request_id += 1;
        self.answers.insert(request_id, answer);
        if let Some(track) = track {
            self.tracks.insert(request_id, track);
        }
        let result = self.command(Command::Control {
            request_id,
            message,
        });
        if result.is_err() {
            self.remove_answer(request_id);
            self.remove_track(request_id);
        }
        result.map(|()| request_id)
    }

    pub(super) fn poll_answer(
        &mut self,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<ControlMessage, Error>> {
        let answer = self.answers.get_mut(&request_id);
        let message = answer.and_then(|answer| answer.message.take());
        match message {
            // The core says so when the session ends. Why it ended helps more.
            Some(ControlMessage::RequestError(error))
                if error.error_code == RequestErrorCode::INTERNAL_ERROR && self.end.is_some() => {}
            Some(ControlMessage::RequestError(error)) => {
                self.remove_answer(request_id);
                return Poll::Ready(Err(Error::Request(error)));
            }
            Some(message) => {
                self.remove_answer(request_id);
                return Poll::Ready(Ok(message));
            }
            None => {}
        }
        if let Some(end) = &self.end {
            return Poll::Ready(Err(end.clone()));
        }
        if let Some(answer) = self.answers.get_mut(&request_id) {
            self.wakes.park(&mut answer.waker, cx);
        }
        Poll::Pending
    }

    /// Nobody waits for it any more.
    pub(super) fn abandon_answer(&mut self, request_id: RequestId) {
        if let Some(answer) = self.answers.get_mut(&request_id) {
            if answer.message.is_some() {
                self.remove_answer(request_id);
            } else {
                answer.is_abandoned = true;
            }
        }
    }

    // --- Tracks

    pub(super) fn poll_item(
        &mut self,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<TrackItem>, Error>> {
        let Some(track) = self.tracks.get_mut(&request_id) else {
            return Poll::Ready(Ok(None));
        };
        if let Some(item) = track.items.pop_front() {
            track.bytes -= item.buffered_size();
            // A subscription goes on after a stream.
            track.is_done = match item {
                TrackItem::PublishDone(_) => true,
                TrackItem::EndOfFetch { .. } | TrackItem::Reset { .. } => track.is_fetch,
                _ => false,
            };
            if track.is_blocked && track.bytes <= self.max_items / 2 {
                track.is_blocked = false;
                let state = FlowControlState::Unblocked;
                // An error: all of it is here already.
                let _ = self.command(Command::FlowControl { request_id, state });
            }
            return Poll::Ready(Ok(Some(item)));
        }
        if track.is_done {
            return Poll::Ready(Ok(None));
        }
        if let Some(code) = track.cancelled {
            return Poll::Ready(Err(Error::DeliveryCancelled(code)));
        }
        if let Some(end) = &self.end {
            return Poll::Ready(Err(end.clone()));
        }
        self.wakes.park(&mut track.reader, cx);
        Poll::Pending
    }

    pub(super) fn poll_update(
        &mut self,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<(RequestId, RequestUpdate)>, Error>> {
        let Some(track) = self.tracks.get_mut(&request_id) else {
            return Poll::Ready(Ok(None));
        };
        if let Some(update) = track.updates.pop_front() {
            return Poll::Ready(Ok(Some(update)));
        }
        if track.cancelled.is_some() || track.is_done {
            return Poll::Ready(Ok(None));
        }
        self.wakes.park(&mut track.update_reader, cx);
        self.poll_no_more()
    }

    /// Its handle goes. `command` ends the request, if it has not ended before.
    pub(super) fn drop_track(&mut self, request_id: RequestId, command: Option<Command>) {
        self.remove_track(request_id);
        self.remove_answer(request_id);
        if let Some(command) = command {
            let _ = self.command(command); // An error: it has ended.
            // The core does not report what we have ended ourselves, but a stream may still have
            // somebody who waits.
            let first = (request_id, DataStreamId::new(0));
            let last = (request_id, DataStreamId::new(u64::MAX));
            let streams = self.writers.range(first..=last);
            for key in streams.map(|(key, _)| *key).collect::<Vec<_>>() {
                self.cancel_writer(key, ResetStreamErrorCode::CANCELLED);
            }
        }
    }

    pub(super) fn publish(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        let track = self.tracks.get(&request_id);
        if let Some(code) = track.and_then(|track| track.cancelled) {
            return Err(Error::DeliveryCancelled(code));
        }
        self.write(request_id, item)
    }

    // --- Requests about namespaces

    /// `None`: the publisher has nothing more to report, and all is gone that it has reported.
    pub(super) fn poll_report(
        &mut self,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Report>, Error>> {
        if let Some(track) = self.tracks.get_mut(&request_id)
            && let Some(report) = track.reports.pop()
        {
            return Poll::Ready(Ok(Some(report)));
        }
        self.poll_ended(request_id, cx).map(|end| match end? {
            None => Ok(None),
            Some(code) => Err(Error::DeliveryCancelled(code)),
        })
    }

    /// Ready when the peer has ended the request. `None`: in good order.
    pub(super) fn poll_ended(
        &mut self,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<ResetStreamErrorCode>, Error>> {
        let Some(track) = self.tracks.get_mut(&request_id) else {
            return Poll::Ready(Ok(None));
        };
        match (track.cancelled, &self.end) {
            (Some(_), _) if track.is_finished => Poll::Ready(Ok(None)),
            // The core ends all requests with the session. Why it ended helps more.
            (Some(ResetStreamErrorCode::SESSION_CLOSED) | None, Some(end)) => {
                Poll::Ready(Err(end.clone()))
            }
            (Some(code), _) => Poll::Ready(Ok(Some(code))),
            (None, None) => {
                self.wakes.park(&mut track.reader, cx);
                Poll::Pending
            }
        }
    }

    /// `message` gets what follows the prefix of the request.
    pub(super) fn report_name(
        &mut self,
        request_id: RequestId,
        namespace: &TrackNamespace,
        message: impl FnOnce(TrackNamespace) -> ControlMessage,
    ) -> Result<(), Error> {
        let track = self.tracks.get(&request_id);
        if let Some(code) = track.and_then(|track| track.cancelled) {
            return Err(Error::DeliveryCancelled(code));
        }
        self.call(|core, now| {
            let prefix = core.track_namespace_prefix(request_id);
            let prefix = prefix.ok_or(moqp::Error::UnknownId)?;
            let suffix = namespace.strip_prefix(prefix);
            let suffix = suffix.ok_or(MoQPublishError::ApiError(
                "the peer has not asked for this namespace",
            ))?;
            let message = message(suffix);
            let command = Command::Control {
                request_id,
                message,
            };
            core.handle_event(Timed::new(now, command))
        })
    }

    // --- Streams

    /// `item`: what the stream begins with, by its ID.
    pub(super) fn poll_begin_stream(
        &mut self,
        request_id: RequestId,
        item: impl FnOnce(DataStreamId) -> TrackItem,
        cx: &mut Context<'_>,
    ) -> Poll<Result<DataStreamId, Error>> {
        let data_stream_id = DataStreamId::new(self.next_data_stream_id);
        self.next_data_stream_id += 1;
        let key = (request_id, data_stream_id);
        let item = item(data_stream_id);
        let writer = Writer {
            kind: StreamKind::of(&item),
            ..Writer::default()
        };
        self.writers.insert(key, writer);
        let result = self.publish(request_id, item);
        let Err(error) = result else {
            return Poll::Ready(Ok(data_stream_id));
        };
        self.remove_writer(key);
        if is_too_far_behind(&error)
            && let Some(track) = self.tracks.get_mut(&request_id)
        {
            // There is no stream, so there will be no event for it.
            self.wakes.park(&mut track.beginner, cx);
            self.has_beginners = true;
            return Poll::Pending;
        }
        Poll::Ready(Err(error))
    }

    fn cancel_writer(&mut self, key: (RequestId, DataStreamId), code: ResetStreamErrorCode) {
        if let Some(writer) = self.writers.get_mut(&key) {
            writer.cancelled.get_or_insert(code);
            writer.pending = None;
            self.wakes.wake(&mut writer.waker);
            let (kind, fin) = (writer.kind, writer.fin);
            if fin {
                self.remove_writer(key); // The application knows it no more.
            }
            self.on_stream_ended(key.0, kind);
        }
    }

    /// The publisher of a FETCH does not have to wait for updates any more.
    fn on_stream_ended(&mut self, request_id: RequestId, kind: StreamKind) {
        if kind == StreamKind::Fetch
            && let Some(track) = self.tracks.get_mut(&request_id)
        {
            track.is_done = true;
            self.wakes.wake(&mut track.update_reader);
        }
    }

    /// There may be room now.
    fn wake_beginners(&mut self) {
        if std::mem::take(&mut self.has_beginners) {
            let tracks = self.tracks.values_mut();
            tracks.for_each(|track| self.wakes.wake(&mut track.beginner));
            if let Some(raw) = &mut self.raw {
                raw.has_room = true;
                self.wakes.event_received = true;
            }
        }
    }

    fn check_writer(&self, key: (RequestId, DataStreamId)) -> Result<&Writer, Error> {
        if let Some(writer) = self.writers.get(&key)
            && writer.cancelled.is_none()
            && self.end.is_none()
        {
            return Ok(writer);
        }
        let cancelled = self.writers.get(&key).and_then(|writer| writer.cancelled);
        // The core cancels all streams when the session ends.
        Err(match (&self.end, cancelled) {
            (Some(end), _) => end.clone(),
            (None, Some(code)) => Error::DeliveryCancelled(code),
            (None, None) => Error::Api(moqp::Error::UnknownId),
        })
    }

    /// Writes `item` and the payload that belongs to it, together and in the poll that is ready.
    /// Before that, nothing has changed.
    pub(super) fn poll_write(
        &mut self,
        key: (RequestId, DataStreamId),
        item: &TrackItem,
        payload: &Bytes,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error>> {
        loop {
            ready!(self.poll_stream(key, cx))?;
            if self.write_header(key, item.clone())? {
                if !payload.is_empty() {
                    self.write_payload(key, payload.clone())?;
                }
                return Poll::Ready(Ok(()));
            }
        }
    }

    /// The same for a piece of the object that was begun.
    pub(super) fn poll_payload(
        &mut self,
        key: (RequestId, DataStreamId),
        payload: &Bytes,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error>> {
        // One that is still there comes first.
        ready!(self.poll_flushed(key, cx))?;
        Poll::Ready(self.write_payload(key, payload.clone()))
    }

    /// Ready when the stream takes an object.
    fn poll_stream(
        &mut self,
        key: (RequestId, DataStreamId),
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error>> {
        let writer = self.check_writer(key)?;
        if writer.pending.is_none() && writer.is_unblocked {
            return Poll::Ready(Ok(()));
        }
        if let Some(writer) = self.writers.get_mut(&key) {
            self.wakes.park(&mut writer.waker, cx);
        }
        Poll::Pending
    }

    /// Ready when all payload has gone.
    fn poll_flushed(
        &mut self,
        key: (RequestId, DataStreamId),
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error>> {
        if self.check_writer(key)?.pending.is_none() {
            return Poll::Ready(Ok(()));
        }
        if let Some(writer) = self.writers.get_mut(&key) {
            self.wakes.park(&mut writer.waker, cx);
        }
        Poll::Pending
    }

    /// `false`: there is no room now, and nothing has changed.
    fn write_header(
        &mut self,
        key: (RequestId, DataStreamId),
        item: TrackItem,
    ) -> Result<bool, Error> {
        let length = match &item {
            TrackItem::BeginObject { length, .. } => *length,
            _ => 0,
        };
        match self.write(key.0, item) {
            Ok(()) => {
                if let Some(writer) = self.writers.get_mut(&key) {
                    writer.missing_payload = length;
                }
                Ok(true)
            }
            // It has said that there is room again later. Otherwise nobody would wake us.
            Err(error)
                if is_too_far_behind(&error)
                    && self.writers.get(&key).is_some_and(|w| !w.is_unblocked) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Takes it, unless the object is not that long. If there is no room now, it goes out later,
    /// also if nobody waits for that.
    fn write_payload(
        &mut self,
        key: (RequestId, DataStreamId),
        payload: Bytes,
    ) -> Result<(), Error> {
        self.check_writer(key)?;
        let item = TrackItem::ObjectPayload {
            data_stream_id: key.1,
            payload: payload.clone(),
        };
        let length = payload.len() as u64;
        // The core looks at the length first, so this says that only the room is missing.
        let pending = match self.write(key.0, item) {
            Ok(()) => None,
            Err(error) if is_too_far_behind(&error) => Some(payload),
            Err(error) => return Err(error),
        };
        if let Some(writer) = self.writers.get_mut(&key) {
            writer.pending = pending;
            writer.missing_payload -= length;
        }
        Ok(())
    }

    /// What `write_payload` has left. While the core is being sorted.
    fn flush(&mut self, key: (RequestId, DataStreamId)) {
        let now = self.now;
        let (Some(writer), Some(core)) = (self.writers.get_mut(&key), &mut self.core) else {
            return;
        };
        let (request_id, data_stream_id) = key;
        let mut write = |item| {
            let data = Timed::new(now, TrackData::new(request_id, item));
            core.handle_write(data)
        };
        if let Some(payload) = &writer.pending {
            let payload = payload.clone();
            let item = TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            };
            let too_far_behind = moqp::Error::from(MoQPublishError::TooFarBehind);
            if write(item) == Err(too_far_behind) {
                return;
            }
            writer.pending = None;
        }
        if writer.fin {
            // An error: it was cancelled in this moment.
            let _ = write(writer.kind.end(data_stream_id));
            self.remove_writer(key);
        }
    }

    pub(super) fn end_stream(&mut self, key: (RequestId, DataStreamId)) -> Result<(), Error> {
        let writer = self.check_writer(key)?;
        let kind = writer.kind;
        if writer.pending.is_some() && writer.missing_payload > 0 {
            // The core would say so only when the payload has gone, and then nobody listens.
            let error = MoQPublishError::ApiError("the last object is not complete");
            return Err(Error::Api(error.into()));
        }
        if let Some(writer) = self.writers.get_mut(&key)
            && writer.pending.is_some()
        {
            writer.fin = true;
        } else {
            self.write(key.0, kind.end(key.1))?;
            self.remove_writer(key);
        }
        self.on_stream_ended(key.0, kind);
        Ok(())
    }

    pub(super) fn reset_stream(
        &mut self,
        key: (RequestId, DataStreamId),
        code: ResetStreamErrorCode,
    ) -> Result<(), Error> {
        let kind = self.check_writer(key).map(|writer| writer.kind);
        self.remove_writer(key);
        let kind = kind?;
        let data_stream_id = key.1;
        let item = TrackItem::Reset {
            data_stream_id,
            code,
        };
        let result = self.write(key.0, item);
        self.on_stream_ended(key.0, kind);
        self.wake_beginners();
        result
    }

    pub(super) fn write_complete(&mut self, key: (RequestId, DataStreamId)) -> Result<(), Error> {
        self.check_writer(key)?;
        self.command(Command::SubgroupComplete {
            request_id: key.0,
            data_stream_id: key.1,
            at: self.now,
        })
    }

    // --- The begin and the end

    /// See `Signals::phase_changed`.
    pub(crate) fn poll_begun(&self) -> Poll<Result<(Arc<Setup>, Version), Error>> {
        if let Some(end) = &self.end {
            return Poll::Ready(Err(end.clone()));
        }
        if let (Some(setup), Some(core)) = (&self.setup, &self.core) {
            return Poll::Ready(Ok((setup.clone(), core.version())));
        }
        Poll::Pending
    }

    /// Ready when the session is over and the peer has been told.
    pub(super) fn poll_over(&self) -> Poll<Result<(), Error>> {
        match &self.end {
            Some(end) if self.is_told => Poll::Ready(if end.is_no_error() {
                Ok(())
            } else {
                Err(end.clone())
            }),
            _ => Poll::Pending,
        }
    }

    /// Wakes everybody. The first reason counts.
    pub(crate) fn finish(&mut self, end: Error) {
        if self.end.is_some() {
            return;
        }
        log::debug!("the session has ended: {end}");
        self.end = Some(end);
        // Nobody can answer them.
        self.requests.clear();
        for track in self.tracks.values_mut() {
            track.updates.clear();
            for waker in track.waiting() {
                self.wakes.wake(waker);
            }
        }
        let answers = self.answers.values_mut();
        answers.for_each(|answer| self.wakes.wake(&mut answer.waker));
        self.writers.retain(|_, writer| {
            writer.pending = None; // It cannot go out any more.
            self.wakes.wake(&mut writer.waker);
            !writer.fin
        });
        self.wakes.request_received = true;
        self.wakes.event_received = true;
        self.wakes.phase_changed = true;
    }

    // --- For the driver

    /// The handshake is through.
    pub(crate) fn begin(&mut self, core: moqp::MoQSession, uri: Option<MoQUri>) {
        self.core = Some(core);
        self.uri = uri;
        if self.is_abandoned() {
            let _ = self.command(Command::Drain);
        }
    }

    /// The application has dropped everything.
    pub(crate) fn is_abandoned(&self) -> bool {
        self.handles == 0
    }

    pub(crate) fn has_ended(&self) -> bool {
        self.end.is_some()
    }

    /// `error`: why the connection was lost, if this says so.
    pub(crate) fn handle_input(
        &mut self,
        input: Timed<TransportInput>,
        error: Option<TransportError>,
    ) {
        self.lost = self.lost.take().or(error);
        if let Some(core) = &mut self.core
            && let Err(error) = core.handle_read(input)
        {
            log::error!("the session refused an input: {error}");
        }
        self.sort();
        self.wake_beginners();
    }

    pub(crate) fn poll_timeout(&mut self) -> Option<Instant> {
        self.core.as_mut()?.poll_timeout()
    }

    pub(crate) fn handle_timeout(&mut self, now: Instant) {
        self.now = self.now.max(now);
        if let Some(core) = &mut self.core
            && let Err(error) = core.handle_timeout(self.now)
        {
            log::error!("the session refused a timeout: {error}");
        }
        self.sort();
        self.wake_beginners();
    }

    /// At once, whatever is still open.
    pub(crate) fn close(&mut self) {
        let _ = self.call(|core, now| core.close(now));
    }

    pub(crate) fn take_actions(&mut self) -> Vec<Timed<TransportAction>> {
        let core = self.core.as_mut();
        let actions = core.map(|core| std::iter::from_fn(|| core.poll_write()).collect());
        actions.unwrap_or_default()
    }

    /// Wakes it when a handle has done something.
    pub(crate) fn set_driver(&mut self, cx: &Context<'_>) {
        self.wakes.park(&mut self.driver, cx);
    }

    /// The driver has nothing more to do.
    pub(crate) fn set_told(&mut self) {
        self.finish(Error::Closed {
            code: SessionCloseErrorCode::INTERNAL_ERROR,
            by_peer: false,
        });
        self.is_told = true;
        self.core = None;
        self.wakes.phase_changed = true;
    }
}

/// For a request that nobody has answered.
pub(super) fn refusal(message: &ControlMessage) -> RequestError {
    let code = match message {
        ControlMessage::Publish(_) | ControlMessage::PublishNamespace(_) => {
            RequestErrorCode::UNINTERESTED
        }
        _ => RequestErrorCode::NOT_SUPPORTED,
    };
    RequestError::new(code, "the application does not take it")
}
