//! What the handles of an application wait for, each by the ID of its request.

use std::collections::{BTreeMap, VecDeque};
use std::task::{Context, Poll, Waker, ready};

use bytes::Bytes;
use moqp::{
    Command, ControlMessage, DataStreamId, Event, FlowControlState, Goaway, MoQPublishError,
    RequestError, RequestErrorCode, RequestId, RequestUpdate, ResetStreamErrorCode, Timed,
    TrackData, TrackItem, TrackNamespace,
};
use sansio::Protocol;

use super::core_session::{self, CoreSession};
use super::events::Events;
use super::reports::{Report, Reports};
use super::wakes::Wakes;
use super::writers::{StreamKey, StreamKind, Writers};
use crate::Error;

/// Each handle calls a method here, with the session of the core.
#[derive(Debug)]
pub(crate) struct Handles {
    /// Without one, nobody can answer new requests.
    sessions: usize,
    next_request_id: u64,
    max_items: usize,

    /// Of the peer. Nobody has fetched them yet.
    requests: VecDeque<(RequestId, ControlMessage)>,
    events: Events,
    /// Our requests and updates that wait for an answer.
    answers: BTreeMap<RequestId, Answer>,
    /// Those with a handle.
    tracks: BTreeMap<RequestId, Track>,
    writers: Writers,
}

#[derive(Debug, Default)]
struct Answer {
    message: Option<ControlMessage>,
    waker: Option<Waker>,
    /// Nobody waits any more, but it still comes.
    is_abandoned: bool,
    /// Of an update: the request, and its prefix from the answer on.
    new_prefix: Option<(RequestId, TrackNamespace)>,
}

/// Any request with a handle, on either side.
#[derive(Debug, Default)]
struct Track {
    /// We fetch it. Then it ends with its only stream.
    is_fetch: bool,
    items: VecDeque<TrackItem>,
    bytes: usize,
    /// The core keeps the rest.
    is_blocked: bool,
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
}

/// Requests of ours begin here. Those below are free for `MoQTSession::with`.
const FIRST_REQUEST_ID: u64 = 1 << 63;

/// `false`: it was made in `MoQTSession::with`, so its events go to `next_event`. A handle
/// that is gone needs none.
fn has_handle(request_id: RequestId) -> bool {
    !matches!(request_id, RequestId::Local(id) if id < FIRST_REQUEST_ID)
}

impl Track {
    fn waiting(&mut self) -> [&mut Option<Waker>; 2] {
        [&mut self.reader, &mut self.update_reader]
    }

    fn with_prefix(prefix: &TrackNamespace) -> Self {
        Self {
            reports: Reports::new(prefix.clone()),
            ..Self::default()
        }
    }
}

impl Handles {
    /// `max_items`: see `Config::subscription_receive`.
    pub(super) fn new(max_items: usize) -> Self {
        Self {
            sessions: 1,
            next_request_id: FIRST_REQUEST_ID,
            max_items,
            requests: VecDeque::new(),
            events: Events::default(),
            answers: BTreeMap::new(),
            tracks: BTreeMap::new(),
            writers: Writers::default(),
        }
    }

    // --- What is removed can still have the waker of a future that is gone.

    fn remove_track(&mut self, request_id: RequestId, wakes: &mut Wakes) {
        if let Some(mut track) = self.tracks.remove(&request_id) {
            for waker in track.waiting() {
                wakes.retire(waker.take());
            }
        }
        self.writers.remove_beginner(request_id, wakes);
    }

    fn remove_answer(&mut self, request_id: RequestId, wakes: &mut Wakes) {
        let answer = self.answers.remove(&request_id);
        wakes.retire(answer.and_then(|answer| answer.waker));
    }

    // --- To the core

    /// Every command goes through here, so that nothing stays in the core that somebody waits for.
    pub(super) fn command(
        &mut self,
        core: &mut CoreSession,
        command: Command,
    ) -> Result<(), Error> {
        let result = core.command(command);
        self.sort(core);
        result
    }

    /// For one request.
    pub(super) fn goaway(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        goaway: Goaway,
    ) -> Result<(), Error> {
        self.command(core, core_session::goaway(request_id, goaway))
    }

    fn write(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        item: TrackItem,
    ) -> Result<(), Error> {
        let result = core.write(request_id, item);
        self.sort(core);
        result
    }

    // --- From the core

    /// Gives everybody what they wait for. Events come first, so that an answer is there
    /// before the data that follows it.
    pub(super) fn sort(&mut self, core: &mut CoreSession) {
        loop {
            if let Some(event) = core.poll_event() {
                self.on_event(core, event);
            } else if let Some(data) = core.poll_read() {
                self.on_data(core, data);
            } else {
                break;
            }
        }
    }

    fn on_event(&mut self, core: &mut CoreSession, event: Event) {
        match event {
            Event::Control {
                request_id,
                message,
            } => self.on_control(core, request_id, message),
            Event::Cancel { request_id, code } => self.on_cancel(core, request_id, code),
            Event::FlowControl {
                request_id,
                data_stream_id,
                state,
            } if has_handle(request_id) => {
                let key = (request_id, data_stream_id);
                self.writers.on_flow_control(key, state, core);
            }
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                code,
            } if has_handle(request_id) => {
                self.cancel_writer((request_id, data_stream_id), code, core.wakes());
            }
            Event::Closed { .. } => self.finish(core.wakes()),
            event => self.report(event, core.wakes()),
        }
    }

    /// For `next_event`.
    fn report(&mut self, event: Event, wakes: &mut Wakes) {
        self.events.push(event);
        wakes.event_received();
    }

    fn on_control(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        message: ControlMessage,
    ) {
        match message {
            message if is_request(&message) => {
                self.tracks.insert(request_id, Track::default());
                self.requests.push_back((request_id, message));
                core.wakes().request_received();
                self.refuse_if_alone(core);
            }
            ControlMessage::RequestUpdate(update) if has_handle(update.existing_request_id) => {
                if let Some(track) = self.tracks.get_mut(&update.existing_request_id) {
                    track.updates.push_back((request_id, update));
                    core.wakes().wake(&mut track.update_reader);
                }
            }
            ControlMessage::RequestUpdate(_) => {
                let event = Event::Control {
                    request_id,
                    message,
                };
                self.report(event, core.wakes())
            }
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
                    core.wakes().wake(&mut track.reader);
                }
            }
            // Not an answer. If the handle is gone, it does not matter.
            ControlMessage::Goaway(_) | ControlMessage::PublishStateNotify(_) => {
                if !has_handle(request_id) || self.tracks.contains_key(&request_id) {
                    {
                        let event = Event::Control {
                            request_id,
                            message,
                        };
                        self.report(event, core.wakes())
                    };
                }
            }
            message => {
                if matches!(message, ControlMessage::RequestUpdateOk(_)) {
                    self.set_prefix(request_id);
                }
                match self.answers.get_mut(&request_id) {
                    Some(answer) if answer.is_abandoned => {
                        self.remove_answer(request_id, core.wakes());
                    }
                    Some(answer) => {
                        answer.message = Some(message);
                        core.wakes().wake(&mut answer.waker);
                    }
                    None if has_handle(request_id) => {}
                    None => {
                        let event = Event::Control {
                            request_id,
                            message,
                        };
                        self.report(event, core.wakes())
                    }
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

    fn on_cancel(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        code: Option<ResetStreamErrorCode>,
    ) {
        let before = self.requests.len();
        self.requests.retain(|(id, _)| *id != request_id);
        if self.requests.len() < before {
            self.remove_track(request_id, core.wakes()); // Nobody has seen it.
            return;
        }
        match self.tracks.get_mut(&request_id) {
            Some(track) => {
                track.cancelled = Some(code.unwrap_or(ResetStreamErrorCode::CANCELLED));
                track.is_finished = code.is_none();
                track.updates.clear(); // The core has forgotten them.
                for waker in track.waiting() {
                    core.wakes().wake(waker);
                }
                self.writers.wake_beginner(request_id, core.wakes());
            }
            None if has_handle(request_id) => {}
            None => self.report(Event::Cancel { request_id, code }, core.wakes()),
        }
    }

    fn on_data(&mut self, core: &mut CoreSession, data: TrackData) {
        let TrackData {
            request_id, item, ..
        } = data;
        let Some(track) = self.tracks.get_mut(&request_id) else {
            log::warn!("{request_id:?} has no handle that takes its data: it is cancelled");
            let code = Some(ResetStreamErrorCode::CANCELLED);
            return core.command_quietly(Command::Cancel { request_id, code });
        };
        track.bytes += item.buffered_size();
        track.items.push_back(item);
        core.wakes().wake(&mut track.reader);
        if !track.is_blocked && track.bytes >= self.max_items {
            track.is_blocked = true;
            let state = FlowControlState::Blocked;
            // An error: the request has ended, and only what the core has comes.
            core.command_quietly(Command::FlowControl { request_id, state });
        }
    }

    // --- Requests of the peer

    /// Nobody can fetch them without a `MoQTSession`.
    fn refuse_if_alone(&mut self, core: &mut CoreSession) {
        while self.sessions == 0
            && let Some((request_id, message)) = self.requests.pop_front()
        {
            self.remove_track(request_id, core.wakes());
            let error = refusal(&message);
            core.command_quietly(Command::Control {
                request_id,
                message: ControlMessage::RequestError(error),
            });
        }
    }

    pub(super) fn add_session(&mut self) {
        self.sessions += 1;
    }

    pub(super) fn drop_session(&mut self, core: &mut CoreSession) {
        self.sessions -= 1;
        self.refuse_if_alone(core);
        self.sort(core);
        core.wake_driver();
    }

    /// See `Signals::request_received`.
    pub(super) fn poll_request(
        &mut self,
        core: &mut CoreSession,
    ) -> Poll<Result<Option<(RequestId, ControlMessage)>, Error>> {
        if let Some((request_id, message)) = self.requests.pop_front() {
            return Poll::Ready(Ok(Some((request_id, message))));
        }
        core.poll_no_more()
    }

    /// It does not matter if the peer has cancelled the request: whoever has the track
    /// learns that next.
    pub(super) fn answer(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        command: Command,
    ) -> Result<(), Error> {
        let track = self.tracks.get(&request_id);
        if track.is_some_and(|track| track.cancelled.is_some()) {
            return Ok(());
        }
        self.command(core, command)
    }

    /// See `Signals::event_received`.
    pub(super) fn poll_event(
        &mut self,
        core: &mut CoreSession,
    ) -> Poll<Result<Option<Event>, Error>> {
        if let Some(event) = self.events.pop() {
            return Poll::Ready(Ok(Some(event)));
        }
        core.poll_no_more()
    }

    // --- Requests of ours

    /// Sends a request or an update, which then waits for its answer.
    pub(super) fn request(
        &mut self,
        core: &mut CoreSession,
        message: ControlMessage,
    ) -> Result<RequestId, Error> {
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
        let result = self.command(
            core,
            Command::Control {
                request_id,
                message,
            },
        );
        if result.is_err() {
            self.remove_answer(request_id, core.wakes());
            self.remove_track(request_id, core.wakes());
        }
        result.map(|()| request_id)
    }

    pub(super) fn poll_answer(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<ControlMessage, Error>> {
        let answer = self.answers.get_mut(&request_id);
        let message = answer.and_then(|answer| answer.message.take());
        match message {
            // The core says so when the session ends. Why it ended helps more.
            Some(ControlMessage::RequestError(error))
                if error.error_code == RequestErrorCode::INTERNAL_ERROR && core.end().is_some() => {
            }
            Some(ControlMessage::RequestError(error)) => {
                self.remove_answer(request_id, core.wakes());
                return Poll::Ready(Err(Error::Request(error)));
            }
            Some(message) => {
                self.remove_answer(request_id, core.wakes());
                return Poll::Ready(Ok(message));
            }
            None => {}
        }
        if let Some(end) = core.end() {
            return Poll::Ready(Err(end.clone()));
        }
        if let Some(answer) = self.answers.get_mut(&request_id) {
            core.wakes().park(&mut answer.waker, cx);
        }
        Poll::Pending
    }

    /// Nobody waits for it any more.
    pub(super) fn abandon_answer(&mut self, core: &mut CoreSession, request_id: RequestId) {
        if let Some(answer) = self.answers.get_mut(&request_id) {
            if answer.message.is_some() {
                self.remove_answer(request_id, core.wakes());
            } else {
                answer.is_abandoned = true;
            }
        }
    }

    // --- Tracks

    pub(super) fn poll_item(
        &mut self,
        core: &mut CoreSession,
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
                let _ = self.command(core, Command::FlowControl { request_id, state });
            }
            return Poll::Ready(Ok(Some(item)));
        }
        if track.is_done {
            return Poll::Ready(Ok(None));
        }
        if let Some(code) = track.cancelled {
            return Poll::Ready(Err(Error::DeliveryCancelled(code)));
        }
        if let Some(end) = core.end() {
            return Poll::Ready(Err(end.clone()));
        }
        core.wakes().park(&mut track.reader, cx);
        Poll::Pending
    }

    pub(super) fn poll_update(
        &mut self,
        core: &mut CoreSession,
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
        core.wakes().park(&mut track.update_reader, cx);
        core.poll_no_more()
    }

    /// Its handle goes. `command` ends the request, if it has not ended before.
    pub(super) fn drop_track(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        command: Option<Command>,
    ) {
        self.remove_track(request_id, core.wakes());
        self.remove_answer(request_id, core.wakes());
        if let Some(command) = command {
            let _ = self.command(core, command); // An error: it has ended.
            // The core does not report what we have ended ourselves, but a stream may still have
            // somebody who waits.
            for key in self.writers.keys(request_id) {
                self.cancel_writer(key, ResetStreamErrorCode::CANCELLED, core.wakes());
            }
        }
    }

    pub(super) fn publish(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        item: TrackItem,
    ) -> Result<(), Error> {
        let track = self.tracks.get(&request_id);
        if let Some(code) = track.and_then(|track| track.cancelled) {
            return Err(Error::DeliveryCancelled(code));
        }
        self.write(core, request_id, item)
    }

    // --- Requests about namespaces

    /// `None`: the publisher has nothing more to report, and all is gone that it has reported.
    pub(super) fn poll_report(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Report>, Error>> {
        if let Some(track) = self.tracks.get_mut(&request_id)
            && let Some(report) = track.reports.pop()
        {
            return Poll::Ready(Ok(Some(report)));
        }
        self.poll_ended(core, request_id, cx).map(|end| match end? {
            None => Ok(None),
            Some(code) => Err(Error::DeliveryCancelled(code)),
        })
    }

    /// Ready when the peer has ended the request. `None`: in good order.
    pub(super) fn poll_ended(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<ResetStreamErrorCode>, Error>> {
        let Some(track) = self.tracks.get_mut(&request_id) else {
            return Poll::Ready(Ok(None));
        };
        match (track.cancelled, core.end()) {
            (Some(_), _) if track.is_finished => Poll::Ready(Ok(None)),
            // The core ends all requests with the session. Why it ended helps more.
            (Some(ResetStreamErrorCode::SESSION_CLOSED) | None, Some(end)) => {
                Poll::Ready(Err(end.clone()))
            }
            (Some(code), _) => Poll::Ready(Ok(Some(code))),
            (None, None) => {
                core.wakes().park(&mut track.reader, cx);
                Poll::Pending
            }
        }
    }

    /// `message` gets what follows the prefix of the request.
    pub(super) fn report_name(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        namespace: &TrackNamespace,
        message: impl FnOnce(TrackNamespace) -> ControlMessage,
    ) -> Result<(), Error> {
        let track = self.tracks.get(&request_id);
        if let Some(code) = track.and_then(|track| track.cancelled) {
            return Err(Error::DeliveryCancelled(code));
        }
        let result = core.call(|session, now| {
            let prefix = session.track_namespace_prefix(request_id);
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
            session.handle_event(Timed::new(now, command))
        });
        self.sort(core);
        result
    }

    // --- Streams

    /// `item`: what the stream begins with, by its ID.
    pub(super) fn poll_begin_stream(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        item: impl FnOnce(DataStreamId) -> TrackItem,
        cx: &mut Context<'_>,
    ) -> Poll<Result<DataStreamId, Error>> {
        let (key, item) = self.writers.begin(request_id, item);
        let result = self.publish(core, request_id, item);
        self.writers.on_begun(key, result, core.wakes(), cx)
    }

    /// Writes `item` and the payload that belongs to it, together and in the poll that is ready.
    /// Before that, nothing has changed.
    pub(super) fn poll_write(
        &mut self,
        core: &mut CoreSession,
        key: StreamKey,
        item: &TrackItem,
        payload: &Bytes,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error>> {
        loop {
            ready!(self.writers.poll_stream(key, core, cx))?;
            let result = self.write(core, key.0, item.clone());
            if self.writers.on_header(key, item, result)? {
                if !payload.is_empty() {
                    self.write_payload(core, key, payload)?;
                }
                return Poll::Ready(Ok(()));
            }
        }
    }

    /// The same for a piece of the object that was begun.
    pub(super) fn poll_payload(
        &mut self,
        core: &mut CoreSession,
        key: StreamKey,
        payload: &Bytes,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error>> {
        // One that is still there comes first.
        ready!(self.writers.poll_flushed(key, core, cx))?;
        Poll::Ready(self.write_payload(core, key, payload))
    }

    fn write_payload(
        &mut self,
        core: &mut CoreSession,
        key: StreamKey,
        payload: &Bytes,
    ) -> Result<(), Error> {
        let item = self.writers.payload(key, payload, core)?;
        let result = self.write(core, key.0, item);
        self.writers.on_payload(key, payload, result)
    }

    pub(super) fn end_stream(
        &mut self,
        core: &mut CoreSession,
        key: StreamKey,
    ) -> Result<(), Error> {
        if let Some(item) = self.writers.end(key, core)? {
            self.write(core, key.0, item)?;
        }
        let kind = self.writers.on_end(key, core.wakes());
        self.on_stream_ended(key.0, kind, core.wakes());
        Ok(())
    }

    pub(super) fn reset_stream(
        &mut self,
        core: &mut CoreSession,
        key: StreamKey,
        code: ResetStreamErrorCode,
    ) -> Result<(), Error> {
        let kind = self.writers.reset(key, core)?;
        let data_stream_id = key.1;
        let item = TrackItem::Reset {
            data_stream_id,
            code,
        };
        let result = self.write(core, key.0, item);
        self.on_stream_ended(key.0, Some(kind), core.wakes());
        self.on_room(core.wakes());
        result
    }

    pub(super) fn write_complete(
        &mut self,
        core: &mut CoreSession,
        key: StreamKey,
    ) -> Result<(), Error> {
        self.writers.is_open(key, core)?;
        let command = Command::SubgroupComplete {
            request_id: key.0,
            data_stream_id: key.1,
            at: core.now(),
        };
        self.command(core, command)
    }

    fn cancel_writer(&mut self, key: StreamKey, code: ResetStreamErrorCode, wakes: &mut Wakes) {
        let kind = self.writers.cancel(key, code, wakes);
        self.on_stream_ended(key.0, kind, wakes);
    }

    /// The publisher of a FETCH does not have to wait for updates any more.
    fn on_stream_ended(
        &mut self,
        request_id: RequestId,
        kind: Option<StreamKind>,
        wakes: &mut Wakes,
    ) {
        if kind == Some(StreamKind::Fetch)
            && let Some(track) = self.tracks.get_mut(&request_id)
        {
            track.is_done = true;
            wakes.wake(&mut track.update_reader);
        }
    }

    /// There may be room to begin a stream.
    pub(super) fn on_room(&mut self, wakes: &mut Wakes) {
        self.writers.wake_beginners(wakes);
    }

    // --- The end

    /// Wakes everybody.
    pub(super) fn finish(&mut self, wakes: &mut Wakes) {
        // Nobody can answer them.
        self.requests.clear();
        for track in self.tracks.values_mut() {
            track.updates.clear();
            for waker in track.waiting() {
                wakes.wake(waker);
            }
        }
        for answer in self.answers.values_mut() {
            wakes.wake(&mut answer.waker);
        }
        self.writers.finish(wakes);
        wakes.request_received();
        wakes.event_received();
    }

    // --- For tests

    /// Of answers, tracks and streams that we write.
    #[cfg(test)]
    pub(crate) fn leftovers(&self) -> [usize; 3] {
        [self.answers.len(), self.tracks.len(), self.writers.len()]
    }

    /// Whether the core keeps the rest of a track, and how many bytes of it are here.
    #[cfg(test)]
    pub(crate) fn buffered(&self, request_id: RequestId) -> (bool, usize) {
        let track = &self.tracks[&request_id];
        (track.is_blocked, track.bytes)
    }

    /// For each stream with payload that we have accepted, but not the core: how much it is.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> Vec<usize> {
        self.writers.pending()
    }
}

/// Whether it begins one, and so has to have an answer.
pub(super) fn is_request(message: &ControlMessage) -> bool {
    matches!(
        message,
        ControlMessage::Subscribe(_)
            | ControlMessage::Publish(_)
            | ControlMessage::Fetch(_)
            | ControlMessage::TrackStatus(_)
            | ControlMessage::PublishNamespace(_)
            | ControlMessage::SubscribeNamespace(_)
            | ControlMessage::SubscribeTracks(_)
    )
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
