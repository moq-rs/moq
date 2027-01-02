//! FETCHes and fills: from the cache as far as it goes, and the rest from the publisher (3.2.3).

use std::time::Duration;

use moqp::code::{RequestErrorCode, ResetStreamErrorCode};
use moqp::filter::{LocationFilter, SubscribeRange, to_fetch_range};
use moqp::message::{ControlMessage, Fetch, FetchOk, RequestError, TrackStatusOk};
use moqp::object::TrackItem;
use moqp::parameter::GroupOrder;
use moqp::track::FullTrackName;
use moqp::transport::FlowControlState;
use moqp::{Command, Error, MoQPublishError, RequestId, TrackData};

use super::fetches::{Advance, AfterFailure, AfterTimeout, FetchId, FetchState, Fill, Written};
use super::peers::{Reader, Request, StatusFor};
use super::{MoQRelay, RequestKey, SessionId, TimerId, TrackId, cancelled};
use crate::SubscriberId;

impl MoQRelay {
    // --- From the subscriber

    pub(super) fn on_fetch(&mut self, key: RequestKey, request: Fetch) {
        let name = request.full_track_name;
        let params = request.params;
        let filter = params.filter.unwrap_or(LocationFilter::None);
        let order = params.group_order.unwrap_or_default();
        let live = self
            .tracks
            .named(&name)
            .filter(|(_, track)| track.is_live());
        let live = live.map(|(_, track)| track.largest());
        let selected = match live {
            Some(largest) => match to_fetch_range(filter, largest) {
                Some(range) => Some(range),
                None => {
                    let reason = "nothing is published there";
                    let code = RequestErrorCode::INVALID_RANGE;
                    return self.peers.reject(key, code, reason);
                }
            },
            None => self.cached_range(&name, filter),
        };
        let id = FetchId(self.next_id());
        self.peers.set_request(key, Request::Fetch(id));
        let state = FetchState::new(id, key, name, filter, order, selected);
        self.start(id, state, params.fill_timeout);
    }

    /// What it selects, if the cache alone can tell: the end is not behind what it knows.
    fn cached_range(&self, name: &FullTrackName, filter: LocationFilter) -> Option<SubscribeRange> {
        let largest = self.cache.as_ref()?.largest(name)?;
        let is_known = match filter {
            LocationFilter::AbsoluteRange { end, .. } => end <= largest,
            LocationFilter::AbsoluteStartGroupEnd { end_group, .. } => end_group < largest.group,
            _ => false,
        };
        is_known.then(|| to_fetch_range(filter, Some(largest)))?
    }

    pub(super) fn fill(
        &mut self,
        track: TrackId,
        subscriber: SubscriberId,
        update: Option<RequestId>,
        selected: SubscribeRange,
        order: GroupOrder,
        timeout: Option<Duration>,
    ) {
        let Some(state) = self.tracks.get_mut(track) else {
            return;
        };
        let Some(key) = state.begin_fill(subscriber) else {
            return;
        };
        let name = state.name().clone();
        let id = FetchId(self.next_id());
        let fill = Fill {
            track,
            subscriber,
            update,
        };
        let state = FetchState::new_fill(id, key, fill, name, order, selected);
        self.start(id, state, timeout);
    }

    /// `timeout`: how long all the publishers may take together. `None`: as long as they like.
    fn start(&mut self, id: FetchId, mut state: FetchState, timeout: Option<Duration>) {
        if timeout == Some(Duration::ZERO) {
            state.set_timed_out();
        }
        let at = timeout.and_then(|timeout| self.now().checked_add(timeout));
        self.timers.arm(TimerId::Fetch(id), at);
        self.fetches.insert(state);
        self.go_on(id);
    }

    /// From where it is, whether or not it knows its range.
    fn go_on(&mut self, id: FetchId) {
        match self.fetches.get(id).map(FetchState::is_range_known) {
            Some(true) => self.advance_fetch(id),
            Some(false) => self.fetch_upstream(id, None),
            None => {}
        }
    }

    /// The subscriber does not want it any more, or its subscription is gone.
    pub(super) fn remove_fetch(&mut self, id: FetchId) {
        let Some(mut state) = self.fetches.remove(id) else {
            return;
        };
        self.timers.arm(TimerId::Fetch(id), None);
        if let Some(cache) = &mut self.cache {
            cache.end_fetched(state.name(), id.0);
        }
        self.cancel_upstream(state.take_upstream());
        if let Some(fill) = state.fill() {
            self.fill_ended(fill.track, fill.subscriber);
        }
    }

    pub(super) fn remove_fills(&mut self, of_track: TrackId, id: SubscriberId) {
        for fill in self.fetches.fills_of(of_track, id) {
            self.remove_fetch(fill);
        }
    }

    // --- To the subscriber

    pub(super) fn read_fetch(&mut self, id: FetchId) -> Option<TrackData> {
        let state = self.fetches.get(id)?;
        let key = state.key();
        if !state.can_be_read() {
            return None;
        }
        if state.is_out_of_items() {
            // It may be in the middle of the cache.
            self.advance_fetch(id);
        }
        let state = self.fetches.get_mut(id)?;
        let item = state.poll_item()?;
        match item {
            TrackItem::BeginFetch { .. } | TrackItem::BeginFill { .. } => {}
            TrackItem::EndOfFetch { .. } | TrackItem::Reset { .. } => {
                let is_fill = state.fill().is_some();
                self.resume_upstream(id);
                if !is_fill {
                    self.peers.remove_request(key);
                }
                self.remove_fetch(id);
            }
            _ => self.resume_upstream(id),
        }
        Some(TrackData::new(key.1, item))
    }

    /// Goes on as far as it can: with what the cache has, until it needs the publisher.
    fn advance_fetch(&mut self, id: FetchId) {
        let (now, max) = (self.now(), self.settings.max_fetch_bytes);
        while let Some(state) = self.fetches.get_mut(id) {
            match state.advance(self.cache.as_mut(), now, max) {
                Advance::Wait => return,
                Advance::Again => self.accept_fetch(id, None),
                Advance::Live => {
                    self.fetches.wait_for_live(id);
                    return self.accept_fetch(id, None);
                }
                Advance::Ask(part) => return self.fetch_upstream(id, Some(part)),
            }
            self.mark_fetch(id);
        }
    }

    fn mark_fetch(&mut self, id: FetchId) {
        if let Some(state) = self.fetches.get(id) {
            self.peers.mark_ready(state.key().0, Reader::Fetch(id));
        }
    }

    /// Sends FETCH_OK if it is not out yet. `ok`: the one of the publisher, if it has just come.
    fn accept_fetch(&mut self, id: FetchId, ok: Option<&FetchOk>) {
        let Some(state) = self.fetches.get_mut(id) else {
            return;
        };
        let Some(end) = state.accept() else {
            return;
        };
        let (key, name) = (state.key(), state.name().clone());
        let cache = self.cache.as_ref();
        let is_end = ok.is_some_and(|ok| ok.end_of_track && ok.end_location == end)
            || cache.is_some_and(|cache| cache.is_end_of_track(&name, end));
        let mut answer = FetchOk::new(end, is_end);
        let track = self.tracks.named(&name);
        let extensions = track.and_then(|(_, track)| track.extensions());
        answer.extensions = match (ok, extensions) {
            (Some(ok), _) => ok.extensions.clone(),
            (None, Some(extensions)) => extensions.clone(),
            (None, None) => cache
                .map(|cache| cache.extensions(&name))
                .unwrap_or_default(),
        };
        self.peers.answer(key, ControlMessage::FetchOk(answer));
        self.mark_fetch(id);
    }

    /// Before FETCH_OK, there is an answer. Later, or for a fill, the stream has to tell (3.4.1).
    fn fail_fetch(&mut self, id: FetchId, error: RequestError) {
        let Some(state) = self.fetches.get(id) else {
            return;
        };
        if !state.is_answered() {
            let key = state.key();
            self.peers.remove_request(key);
            self.remove_fetch(id);
            return self.peers.answer(key, ControlMessage::RequestError(error));
        }
        let code = match error.error_code {
            RequestErrorCode::MALFORMED_TRACK => ResetStreamErrorCode::MALFORMED_TRACK,
            RequestErrorCode::INTERNAL_ERROR => ResetStreamErrorCode::INTERNAL_ERROR,
            _ => ResetStreamErrorCode::UNKNOWN_OBJECT_STATUS,
        };
        self.reset_fetch(id, code);
    }

    fn reset_fetch(&mut self, id: FetchId, code: ResetStreamErrorCode) {
        if let Some(state) = self.fetches.get_mut(id) {
            let upstream = state.reset(code);
            self.cancel_upstream(upstream);
            self.mark_fetch(id);
        }
    }

    /// Our request for a publisher, which nobody needs any more.
    fn cancel_upstream(&mut self, upstream: Option<RequestKey>) {
        if let Some(key) = upstream {
            self.peers.remove_request(key);
            self.peers.command(key.0, cancelled(key.1));
        }
    }

    // --- To the publisher

    /// Asks for a part. `None`: for all that the subscriber wants, because nobody here knows how
    /// much that is.
    fn fetch_upstream(&mut self, id: FetchId, part: Option<SubscribeRange>) {
        let Some(state) = self.fetches.get(id) else {
            return;
        };
        if state.is_timed_out() {
            let error = RequestError::new(RequestErrorCode::TIMEOUT, "the publisher is not asked");
            return self.fail_fetch(id, error);
        }
        let Some(publisher) = self.next_publisher(state) else {
            let code = RequestErrorCode::DOES_NOT_EXIST;
            let error = RequestError::new(code, "nobody publishes this track");
            return self.give_up_fetch(id, error);
        };
        let message = ControlMessage::Fetch(state.request_for(part));
        let what = Request::UpstreamFetch(id);
        let request_id = self.peers.send_request(publisher, what, message);
        if let Some(state) = self.fetches.get_mut(id) {
            state.set_upstream((publisher, request_id), part);
        }
    }

    /// The best one that has not failed yet.
    fn next_publisher(&self, state: &FetchState) -> Option<SessionId> {
        let publishers = self.all_publishers_of(state.name(), state.key().0);
        let mut publishers = publishers.into_iter();
        publishers.find(|publisher| !state.has_failed(*publisher))
    }

    /// No publisher can tell more. If the subscriber has nothing yet, it hears why.
    fn give_up_fetch(&mut self, id: FetchId, error: RequestError) {
        match self.fetches.get_mut(id).map(FetchState::give_up) {
            Some(true) => self.advance_fetch(id),
            Some(false) => self.fail_fetch(id, error),
            None => {}
        }
    }

    pub(super) fn on_upstream_fetch_failed(&mut self, id: FetchId, error: RequestError) {
        let Some(state) = self.fetches.get_mut(id) else {
            return;
        };
        let Some(after) = state.on_failure() else {
            return;
        };
        if let Some(cache) = &mut self.cache {
            cache.end_fetched(state.name(), id.0);
        }
        if after == AfterFailure::Reset {
            return self.reset_fetch(id, ResetStreamErrorCode::UNKNOWN_OBJECT_STATUS);
        }
        let has_another = self.fetches.get(id);
        let has_another = has_another.and_then(|state| self.next_publisher(state));
        if has_another.is_some() && error.error_code != RequestErrorCode::INVALID_RANGE {
            return self.go_on(id);
        }
        self.give_up_fetch(id, error);
    }

    /// Draft 18 can only ask for a range, so we first have to know where the track is.
    pub(super) fn on_fetch_not_supported(&mut self, key: RequestKey, error: Error) {
        let Some(Request::UpstreamFetch(id)) = self.peers.remove_request(key) else {
            return;
        };
        let Some(state) = self.fetches.get_mut(id) else {
            return;
        };
        state.take_upstream();
        let (name, asks) = (state.name().clone(), state.key().0);
        let needs_largest = state.needs_largest();
        if !needs_largest || !self.ask_status(&name, asks, StatusFor::Fetch(id)) {
            self.fail_fetch(id, error.into());
        }
    }

    pub(super) fn on_fetch_status(
        &mut self,
        id: FetchId,
        publisher: SessionId,
        answer: Result<TrackStatusOk, RequestError>,
    ) {
        let Some(state) = self.fetches.get_mut(id) else {
            return;
        };
        match answer {
            Ok(ok) if state.select(ok.largest) => self.advance_fetch(id),
            Ok(_) => {
                let reason = "nothing is published there";
                let error = RequestError::new(RequestErrorCode::INVALID_RANGE, reason);
                self.fail_fetch(id, error);
            }
            Err(error) => {
                state.add_failed(publisher);
                self.fail_fetch(id, error);
            }
        }
    }

    // --- From the publisher

    pub(super) fn on_fetch_ok(&mut self, key: RequestKey, ok: FetchOk) {
        let Some(Request::UpstreamFetch(id)) = self.peers.request(key).cloned() else {
            return;
        };
        let Some(state) = self.fetches.get_mut(id) else {
            return;
        };
        if let Some(cache) = &mut self.cache {
            cache.set_extensions(state.name(), &ok.extensions);
        }
        let Some(early) = state.on_ok(ok.end_location) else {
            let error = RequestError::new(RequestErrorCode::INVALID_RANGE, "nothing is there");
            // Its data may be on the way, or even have to wait.
            self.cancel_upstream(Some(key));
            return self.on_upstream_fetch_failed(id, error);
        };
        self.accept_fetch(id, Some(&ok));
        for item in early {
            self.on_fetched_item(id, key, item);
        }
        // Not all of it may be for the subscriber.
        self.resume_upstream(id);
    }

    pub(super) fn on_fetched_item(&mut self, id: FetchId, key: RequestKey, item: TrackItem) {
        let now = self.now();
        let Some(state) = self.fetches.get_mut(id) else {
            return;
        };
        match state.write(key, item, self.cache.as_mut(), now) {
            Ok(Written::Nothing) => return,
            Ok(Written::Early) => return self.hold_upstream(id),
            Ok(Written::Queued) => {}
            Ok(Written::End) => {
                // Its answer has been there before, or does not matter any more.
                self.end_upstream(id);
                return self.advance_fetch(id);
            }
            Ok(Written::Reset(code)) => {
                let error_code = match code {
                    ResetStreamErrorCode::MALFORMED_TRACK => RequestErrorCode::MALFORMED_TRACK,
                    _ => RequestErrorCode::INTERNAL_ERROR,
                };
                let error = RequestError::new(error_code, "the publisher has reset its stream");
                self.peers.remove_request(key);
                return self.on_upstream_fetch_failed(id, error);
            }
            Err(error) => return self.on_malformed_fetch(id, &error),
        }
        if state.is_over() {
            let upstream = state.take_upstream();
            self.cancel_upstream(upstream);
            self.advance_fetch(id);
        }
        self.mark_fetch(id);
        self.hold_upstream(id);
    }

    /// The subscriber reads more slowly than the publisher writes.
    fn hold_upstream(&mut self, id: FetchId) {
        let max = self.settings.max_fetch_bytes;
        let held = self.fetches.get_mut(id).and_then(|state| state.hold(max));
        self.control_upstream(held, FlowControlState::Blocked);
    }

    /// There is room again.
    fn resume_upstream(&mut self, id: FetchId) {
        let max = self.settings.max_fetch_bytes;
        let resumed = self.fetches.get_mut(id).and_then(|state| state.resume(max));
        self.control_upstream(resumed, FlowControlState::Unblocked);
    }

    fn control_upstream(&mut self, upstream: Option<RequestKey>, state: FlowControlState) {
        if let Some((session_id, request_id)) = upstream {
            let command = Command::FlowControl { request_id, state };
            self.peers.command(session_id, command);
        }
    }

    fn end_upstream(&mut self, id: FetchId) {
        if let Some(state) = self.fetches.get_mut(id)
            && let Some(key) = state.take_upstream()
        {
            // If FETCH_OK is still to come, nobody needs it.
            self.peers.remove_request(key);
            if let Some(cache) = &mut self.cache {
                cache.end_fetched(state.name(), id.0);
            }
        }
    }

    fn on_malformed_fetch(&mut self, id: FetchId, error: &MoQPublishError) {
        if let Some(state) = self.fetches.get(id) {
            let name = state.name().clone();
            self.on_malformed(&name, error);
        }
    }

    /// All of this track.
    pub(super) fn reset_fetches(&mut self, name: &FullTrackName, code: ResetStreamErrorCode) {
        for id in self.fetches.of_track(name) {
            let error = RequestError::new(RequestErrorCode::MALFORMED_TRACK, "malformed track");
            match self.fetches.get(id) {
                Some(state) if !state.is_answered() => self.fail_fetch(id, error),
                _ => self.reset_fetch(id, code),
            }
        }
    }

    /// Something has happened to the subscription that they wait for.
    pub(super) fn retry_live_fetches(&mut self, name: &FullTrackName) {
        for id in self.fetches.take_waiting(name) {
            self.advance_fetch(id);
        }
    }

    // --- Time

    /// The publishers have had their time (9.20.16). What we have still goes out.
    pub(super) fn on_fetch_timeout(&mut self, id: FetchId) {
        let Some(state) = self.fetches.get_mut(id) else {
            return;
        };
        let upstream = match state.on_timeout() {
            AfterTimeout::Nothing => return,
            AfterTimeout::FinishObject => return self.accept_fetch(id, None),
            AfterTimeout::Stop(upstream) => upstream,
        };
        let is_known = state.is_range_known();
        self.cancel_upstream(upstream);
        self.fetches.stop_waiting(id);
        if is_known {
            self.advance_fetch(id);
        } else {
            let reason = "the publisher has not answered in time";
            self.fail_fetch(id, RequestError::new(RequestErrorCode::TIMEOUT, reason));
        }
    }
}
