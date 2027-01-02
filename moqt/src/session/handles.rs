//! What the handles of an application wait for, each by the ID of its request.

use std::collections::BTreeMap;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use moqp::code::{RequestErrorCode, ResetStreamErrorCode};
use moqp::message::{ControlMessage, Goaway, RequestError, RequestUpdate};
use moqp::object::{DataStreamId, TrackItem};
use moqp::track::TrackNamespace;
use moqp::{Command, Event, MoQPublishError, Ready, RequestId, Timed};
use sansio::Protocol;

use super::core_session::{self, CoreSession};
use super::reports::{Report, Reports};
use super::request_notices::RequestNotice;
use super::track::{Answer, Track};
use super::wakes::Wakes;
use super::writers::{StreamKey, StreamKind, Writers};
use crate::Error;

/// Each handle calls a method here, with the session of the core.
///
/// What a handle has not taken waits in the core, where the limits are. Only what somebody has to
/// act on is taken at once: answers, cancellations, flow control and what the peer says about a
/// request. There is a small number of these for each request.
#[derive(Debug)]
pub(crate) struct Handles {
    /// Without one, nobody can answer new requests.
    sessions: usize,
    next_request_id: u64,
    /// Our requests and updates that wait for an answer.
    answers: BTreeMap<RequestId, Answer>,
    /// Those with a handle.
    tracks: BTreeMap<RequestId, Track>,
    writers: Writers,
}

impl Default for Handles {
    fn default() -> Self {
        Self {
            sessions: 1,
            next_request_id: 0,
            answers: BTreeMap::new(),
            tracks: BTreeMap::new(),
            writers: Writers::default(),
        }
    }
}

impl Handles {
    // --- What is removed can still have the waker of a future that is gone.

    fn remove_track(&mut self, request_id: RequestId, core: &mut CoreSession) {
        let wakes = core.wakes();
        if let Some(track) = self.tracks.remove(&request_id) {
            track.retire(wakes);
            // Their answers do not come any more.
            self.answers.retain(|_, answer| {
                let is_kept = answer.updates != Some(request_id);
                if !is_kept {
                    wakes.retire(answer.waker.take());
                }
                is_kept
            });
        }
        self.writers.remove_beginner(request_id, core);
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

    /// Gives everybody what they wait for, or wakes them if it can stay in the core.
    pub(super) fn sort(&mut self, core: &mut CoreSession) {
        self.sort_output(core);
        self.writers.wake_beginner(core);
    }

    fn sort_output(&mut self, core: &mut CoreSession) {
        while let Some(ready) = core.poll_ready() {
            match ready {
                Ready::Request => {
                    core.wakes().request_received();
                    self.refuse_if_alone(core);
                }
                Ready::SessionEvent => core.wakes().event_received(),
                Ready::Signal(request_id) => {
                    while let Some(event) = core.take(|it| it.poll_request_event(request_id)) {
                        self.on_event(core, event);
                    }
                }
                Ready::Update(request_id) => match self.tracks.get_mut(&request_id) {
                    Some(track) if track.updates.is_dropped() => {
                        refuse_updates(core, request_id);
                    }
                    Some(track) => core.wakes().wake(&mut track.updates.waker),
                    None => core.discard(request_id),
                },
                Ready::Data(request_id) => match self.tracks.get_mut(&request_id) {
                    Some(track) => core.wakes().wake(&mut track.reader),
                    // The handle is gone, so nobody wants it any more.
                    None => {
                        let code = Some(ResetStreamErrorCode::CANCELLED);
                        core.command_quietly(Command::Cancel { request_id, code });
                        core.discard(request_id);
                    }
                },
                _ => {}
            }
        }
        if core.look() {
            self.finish(core.wakes());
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
            } => {
                let key = (request_id, data_stream_id);
                self.writers.on_flow_control(key, state, core);
            }
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                code,
            } => {
                self.cancel_writer((request_id, data_stream_id), code, core.wakes());
            }
            _ => {} // The others are not about one request.
        }
    }

    fn on_control(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        message: ControlMessage,
    ) {
        match message {
            ControlMessage::Namespace(namespace) => {
                self.on_report(request_id, core.wakes(), |reports| {
                    reports.on_namespace(&namespace.track_namespace_suffix);
                });
            }
            ControlMessage::NamespaceDone(done) => {
                self.on_report(request_id, core.wakes(), |reports| {
                    reports.on_namespace_done(&done.track_namespace_suffix);
                });
            }
            ControlMessage::PublishBlocked(blocked) => {
                self.on_report(request_id, core.wakes(), |reports| {
                    let suffix = &blocked.track_namespace_suffix;
                    reports.on_publish_blocked(suffix, blocked.track_name);
                });
            }
            // Not an answer. If the handle is gone, it does not matter.
            ControlMessage::Goaway(goaway) => {
                self.on_notice(request_id, RequestNotice::Goaway(goaway), core.wakes());
            }
            ControlMessage::PublishStateNotify(notify) => {
                let notice = RequestNotice::PublishStateNotify(notify);
                self.on_notice(request_id, notice, core.wakes());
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
                    None => {} // Nobody has waited for it since the handle is gone.
                }
            }
        }
    }

    fn on_notice(&mut self, request_id: RequestId, notice: RequestNotice, wakes: &mut Wakes) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.notices.push(notice, wakes);
        }
    }

    /// For a request about namespaces.
    fn on_report(
        &mut self,
        request_id: RequestId,
        wakes: &mut Wakes,
        add: impl FnOnce(&mut Reports),
    ) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            add(&mut track.reports);
            wakes.wake(&mut track.reader);
        }
    }

    /// The peer has agreed. This is about what comes after that, so it cannot wait until
    /// somebody looks at the answer.
    fn set_prefix(&mut self, update_id: RequestId) {
        if let Some(answer) = self.answers.get_mut(&update_id)
            && let (Some(request_id), Some(prefix)) = (answer.updates, answer.new_prefix.take())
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
        // Otherwise the handle is gone.
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.cancelled = Some(code.unwrap_or(ResetStreamErrorCode::CANCELLED));
            track.is_finished = code.is_none();
            track.wake_all(core.wakes());
            self.writers.cancel_beginner(request_id, core.wakes());
        }
    }

    // --- Requests of the peer

    /// Nobody can fetch them without a `MoQTSession`.
    fn refuse_if_alone(&mut self, core: &mut CoreSession) {
        while self.sessions == 0
            && let Some((request_id, message)) = take_request(core)
        {
            core.command_quietly(Command::Control {
                request_id,
                message: ControlMessage::RequestError(refusal(&message)),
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
        // Nobody can answer them after the end.
        let request = core.end().is_none().then(|| take_request(core)).flatten();
        let Some((request_id, message)) = request else {
            return core.poll_no_more();
        };
        self.tracks.insert(request_id, Track::default());
        self.sort(core); // What has followed it, and the next ones.
        Poll::Ready(Ok(Some((request_id, message))))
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
        while let Some(event) = core.take(moqp::MoQSession::poll_session_event) {
            self.sort(core);
            // It is in `peer_setup`.
            if !matches!(event, Event::Setup(_)) {
                return Poll::Ready(Ok(Some(event)));
            }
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
        if let ControlMessage::RequestUpdate(update) = &message {
            answer.updates = Some(update.existing_request_id);
            answer.new_prefix = update.params.track_namespace_prefix.clone();
        }
        let track = Track::for_request(&message);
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
            self.remove_track(request_id, core);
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
        if let Some(data) = core.take(|session| session.poll_request_data(request_id)) {
            let item = data.item;
            // A subscription goes on after a stream.
            let is_done = match item {
                TrackItem::PublishDone(_) => true,
                TrackItem::EndOfFetch { .. } | TrackItem::Reset { .. } => track.is_fetch,
                _ => false,
            };
            if is_done {
                track.set_done(core.wakes());
            }
            self.sort(core);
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
        if let Some(update) = take_update(core, request_id) {
            self.sort(core);
            return Poll::Ready(Ok(Some(update)));
        }
        if track.has_ended(core.end().is_some()) {
            return Poll::Ready(Ok(None));
        }
        core.wakes().park(&mut track.updates.waker, cx);
        core.poll_no_more()
    }

    pub(super) fn take_updates(&mut self, request_id: RequestId) -> Result<(), Error> {
        let track = self.tracks.get_mut(&request_id);
        track.map_or(Ok(()), |track| {
            track.updates.take("somebody has taken the updates already")
        })
    }

    /// Nobody will read them.
    pub(super) fn drop_updates(&mut self, core: &mut CoreSession, request_id: RequestId) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.updates.drop(core.wakes());
            refuse_updates(core, request_id);
            self.sort(core);
        }
    }

    pub(super) fn poll_notice(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<RequestNotice>, Error>> {
        let Some(track) = self.tracks.get_mut(&request_id) else {
            return Poll::Ready(Ok(None));
        };
        if let Some(notice) = track.notices.pop() {
            return Poll::Ready(Ok(Some(notice)));
        }
        if track.has_ended(core.end().is_some()) {
            return Poll::Ready(Ok(None));
        }
        core.wakes().park(&mut track.notices.receiver.waker, cx);
        core.poll_no_more()
    }

    pub(super) fn take_notices(&mut self, request_id: RequestId) -> Result<(), Error> {
        let track = self.tracks.get_mut(&request_id);
        track.map_or(Ok(()), |track| {
            let taken = "somebody has taken the notices already";
            track.notices.receiver.take(taken)
        })
    }

    pub(super) fn drop_notices(&mut self, core: &mut CoreSession, request_id: RequestId) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.notices.drop(core.wakes());
        }
    }

    /// Its handle goes. `command` ends the request, if it has not ended before.
    pub(super) fn drop_track(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        command: Option<Command>,
    ) {
        let had_track = self.tracks.contains_key(&request_id);
        self.remove_track(request_id, core);
        self.remove_answer(request_id, core.wakes());
        if let Some(command) = command {
            let _ = self.command(core, command); // An error: it has ended.
            // The core does not report what we have ended ourselves, but a stream may still have
            // somebody who waits.
            for key in self.writers.keys(request_id) {
                self.cancel_writer(key, ResetStreamErrorCode::CANCELLED, core.wakes());
            }
        }
        if had_track {
            core.discard(request_id);
            self.sort(core);
        }
    }

    pub(super) fn publish(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        item: TrackItem,
    ) -> Result<(), Error> {
        self.check_not_cancelled(request_id)?;
        self.write(core, request_id, item)
    }

    fn check_not_cancelled(&self, request_id: RequestId) -> Result<(), Error> {
        let track = self.tracks.get(&request_id);
        let code = track.and_then(|track| track.cancelled);
        code.map_or(Ok(()), |code| Err(Error::DeliveryCancelled(code)))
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
        let (key, item) = self.writers.begin(request_id, item, core.wakes());
        let result = self.check_not_cancelled(request_id);
        let result = result.and_then(|()| core.write(request_id, item));
        // Whether it is the turn of the next one depends on what becomes of this one.
        self.sort_output(core);
        self.writers.on_begun(key, result, core, cx)
    }

    /// The future that has waited for [`poll_begin_stream`](Self::poll_begin_stream) is gone.
    pub(super) fn drop_beginner(&mut self, core: &mut CoreSession, request_id: RequestId) {
        self.writers.remove_beginner(request_id, core);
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

    /// Ready when the stream accepts a piece, whether there is room for it or not.
    pub(super) fn poll_flushed(
        &mut self,
        core: &mut CoreSession,
        key: StreamKey,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error>> {
        self.writers.poll_flushed(key, core, cx)
    }

    /// Writes a piece of the object that was begun. No other one may wait, see
    /// [`poll_flushed`](Self::poll_flushed).
    pub(super) fn write_payload(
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
            track.set_done(wakes);
        }
    }

    // --- The end

    /// Wakes everybody.
    pub(super) fn finish(&mut self, wakes: &mut Wakes) {
        for track in self.tracks.values_mut() {
            track.wake_all(wakes);
        }
        for answer in self.answers.values_mut() {
            wakes.wake(&mut answer.waker);
        }
        self.writers.finish(wakes);
        wakes.all_requests_received();
        wakes.all_events_received();
    }

    // --- For tests

    /// Of answers, tracks and streams that we write.
    #[cfg(test)]
    pub(crate) fn leftovers(&self) -> [usize; 3] {
        [self.answers.len(), self.tracks.len(), self.writers.len()]
    }

    /// For each stream with payload that we have accepted, but not the core: how much it is.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> Vec<usize> {
        self.writers.pending()
    }
}

/// The oldest one of the peer that nobody has seen.
fn take_request(core: &mut CoreSession) -> Option<(RequestId, ControlMessage)> {
    message_of(core.take(moqp::MoQSession::poll_request)?)
}

/// The next update that the peer has sent for a request. The core keeps back what nobody can
/// answer any more.
fn take_update(
    core: &mut CoreSession,
    request_id: RequestId,
) -> Option<(RequestId, RequestUpdate)> {
    let update = core.take(|session| session.poll_request_update(request_id))?;
    match message_of(update)? {
        (update_id, ControlMessage::RequestUpdate(update)) => Some((update_id, update)),
        _ => None,
    }
}

fn message_of(event: Event) -> Option<(RequestId, ControlMessage)> {
    match event {
        Event::Control {
            request_id,
            message,
        } => Some((request_id, message)),
        _ => None,
    }
}

/// In order. This may end the request.
fn refuse_updates(core: &mut CoreSession, request_id: RequestId) {
    while let Some((request_id, _)) = take_update(core, request_id) {
        core.command_quietly(Command::Control {
            request_id,
            message: ControlMessage::RequestError(update_refusal()),
        });
    }
}

/// For an update that nobody has answered.
pub(super) fn update_refusal() -> RequestError {
    let code = RequestErrorCode::NOT_SUPPORTED;
    RequestError::new(code, "the application does not take updates")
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
