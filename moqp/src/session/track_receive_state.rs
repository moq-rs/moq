//! Our subscriptions, until their PUBLISH_DONE and all of their data are there. The data itself is
//! in [`ReceiveStreams`](super::receive_streams::ReceiveStreams).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use super::bidi_stream_control::{Request, Track};
use super::receive_streams::{Ended, Selection, TrackState};
use super::{MoQSession, api_error};
use crate::code::{PublishDoneStatusCode, ResetStreamErrorCode, SessionCloseErrorCode};
use crate::compat18::must_trim;
use crate::error::ParseError;
use crate::filter::LocationFilter;
use crate::message::{Fetch, PublishDone};
use crate::property::TrackProperties;
use crate::timers::TimerId;
use crate::track::{AbsoluteLocation, FullTrackName};
use crate::transport::{FlowControlState, StreamId};
use crate::{Error, RequestId};

#[derive(Debug, Default)]
pub(super) struct SubscribeTrackReceiveState {
    /// From the answer, or from the PUBLISH.
    pub(super) largest: Option<AbsoluteLocation>,
    pub(super) has_dynamic_groups: bool,
    // Draft 18 only.
    /// FETCHes of ours that stand in for a fill, and that have not ended.
    pub(super) fill_fetches: BTreeSet<RequestId>,
    /// One that has to wait for SUBSCRIBE_OK.
    pub(super) fill_after_ok: Option<Fetch>,
    /// One that failed before SUBSCRIBE_OK.
    pub(super) failed_fill: Option<ResetStreamErrorCode>,
    /// The larger delivery timeout of the track.
    pub(super) delivery_timeout: Option<Duration>,
    /// It waits for the end of all streams.
    pub(super) publish_done: Option<PublishDone>,
    /// When it came.
    pub(super) publish_done_at: Option<Instant>,
}

impl SubscribeTrackReceiveState {
    pub(super) fn new(largest: Option<AbsoluteLocation>, properties: &TrackProperties) -> Self {
        let mut state = Self::default();
        state.accept(largest, properties);
        state
    }

    pub(super) fn accept(
        &mut self,
        largest: Option<AbsoluteLocation>,
        properties: &TrackProperties,
    ) {
        self.largest = largest;
        self.delivery_timeout = properties
            .object_delivery_timeout
            .max(properties.subgroup_delivery_timeout);
        self.has_dynamic_groups = properties.dynamic_groups == Some(true);
    }
}

impl Request {
    /// `None`: it is no subscription of ours.
    pub(super) fn selection(&self) -> Option<Selection> {
        let Track::Subscriber(subscriber) = &self.track else {
            return None;
        };
        let state = if self.accepted {
            TrackState::Accepted
        } else if self.is_ours {
            TrackState::Subscribing
        } else {
            TrackState::Offered
        };
        let updates = self.sent_updates.iter();
        Some(Selection {
            state,
            settings: self.settings.clone(),
            updates: updates.map(|update| update.selection()).collect(),
            largest: subscriber.largest,
        })
    }
}

impl MoQSession {
    /// Has to follow each change of a subscription that decides which objects we take.
    pub(super) fn on_selection_changed(&mut self, request_id: RequestId) {
        let request = self.requests.get(request_id);
        if let Some(selection) = request.and_then(Request::selection) {
            self.receive.set_selection(request_id, selection);
        }
    }

    /// We ask for `filter`.
    pub(super) fn note_filter(&mut self, request_id: RequestId, filter: Option<LocationFilter>) {
        if filter.is_some_and(|filter| must_trim(self.context.version(), filter)) {
            self.receive.trim(request_id);
        }
    }

    // --- Aliases

    /// Before anything is done with an alias from the peer. `false`: the peer uses the alias for
    /// another track, and the session is closed.
    pub(super) fn check_alias(&mut self, alias: u64, full_track_name: &FullTrackName) -> bool {
        let requests = self.receive.other_users(alias, full_track_name);
        // After PUBLISH_DONE, the alias is free again.
        let is_ending = |id: &RequestId| self.requests.get(*id).is_some_and(Request::is_ending);
        if !requests.iter().all(is_ending) {
            self.close_with(
                SessionCloseErrorCode::DUPLICATE_TRACK_ALIAS,
                "one alias for two tracks",
            );
            return false;
        }
        for request_id in requests {
            let code = ResetStreamErrorCode::CANCELLED;
            // Only if it had none.
            let done = PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, "");
            self.end_subscription(request_id, code, done);
            self.remove_request(request_id, code);
        }
        true
    }

    /// `release_alias` has to follow when the subscription is accepted.
    pub(super) fn add_alias(&mut self, request_id: RequestId, alias: u64) {
        if let Some(request) = self.requests.get(request_id) {
            let full_track_name = request.full_track_name.clone();
            let (context, output) = (&self.context, &mut self.output);
            self.receive
                .add_alias(context, output, request_id, full_track_name, alias);
        }
    }

    /// Everything that has waited for the alias or for the application.
    pub(super) fn release_alias(&mut self, alias: u64) {
        self.receive
            .release_datagrams(&self.context, &mut self.output, alias);
        for stream_id in self.receive.held_streams_of(alias) {
            let (context, output) = (&self.context, &mut self.output);
            let ended = self.receive.release_stream(context, output, stream_id);
            self.on_streams_ended(ended);
        }
    }

    // --- Streams

    /// New bytes are there.
    pub(super) fn read_data_stream(&mut self, stream_id: StreamId, fin: bool) {
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.receive.read(context, output, stream_id, fin);
        self.on_streams_read(ended);
    }

    pub(super) fn on_streams_read(&mut self, ended: Result<Vec<Ended>, ParseError>) {
        match ended {
            Ok(ended) => self.on_streams_ended(ended),
            Err(error) => self.close_on(error),
        }
    }

    pub(super) fn on_streams_ended(&mut self, ended: Vec<Ended>) {
        for ended in ended {
            match ended {
                Ended::Subscription(request_id) => self.check_publish_done(request_id),
                Ended::Fetch(request_id) => self.on_fetch_data_ended(request_id),
                Ended::Fill {
                    fetch_id,
                    subscription,
                } => self.on_fill_ended(fetch_id, subscription),
            }
        }
    }

    pub(super) fn give_up_unread_streams(&mut self) {
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.receive.give_up_unread_streams(context, output);
        self.on_streams_ended(ended);
    }

    /// Whether the application takes the data of this subscription. It may pause
    /// one that has ended, as long as it has not read the end.
    pub(super) fn flow_control(
        &mut self,
        request_id: RequestId,
        state: FlowControlState,
    ) -> Result<(), Error> {
        let is_paused = self.receive.is_paused(request_id);
        match self.requests.get(request_id) {
            Some(request) if request.is_publisher() => {
                return Err(api_error("we publish this track, so no data comes in"));
            }
            Some(request) if matches!(request.track, Track::Namespaces(_)) => {
                return Err(api_error("a request about namespaces has no data"));
            }
            None if !is_paused => {
                self.check_open(request_id)?;
                return Err(api_error("an update has no data"));
            }
            _ => {}
        }
        let (context, output) = (&self.context, &mut self.output);
        match state {
            FlowControlState::Blocked if !is_paused => {
                self.receive.pause_request(context, output, request_id);
            }
            FlowControlState::Unblocked if is_paused => {
                self.receive.unpause_request(context, output, request_id);
            }
            FlowControlState::Blocked | FlowControlState::Unblocked => {}
        }
        Ok(())
    }

    // --- The end of a subscription

    /// An accepted subscription ends without PUBLISH_DONE, or without the data
    /// that belongs to it. The streams end first.
    pub(super) fn end_subscription(
        &mut self,
        request_id: RequestId,
        code: ResetStreamErrorCode,
        publish_done: PublishDone,
    ) {
        let (context, output) = (&self.context, &mut self.output);
        self.receive
            .reset_receivers(context, output, request_id, code);
        let real = self
            .requests
            .subscriber(request_id)
            .and_then(|subscriber| subscriber.publish_done.take());
        let done = real.unwrap_or(publish_done);
        self.receive
            .deliver_publish_done(&self.context, &mut self.output, request_id, done);
    }

    /// Part of `remove_request`.
    pub(super) fn stop_receiving(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        self.output
            .cancel(TimerId::PublishDoneStreamCount(request_id));
        let (context, output) = (&self.context, &mut self.output);
        self.receive.stop_fetches(context, output, request_id, code);
        if let Some(subscriber) = self.requests.subscriber(request_id) {
            for fetch_id in std::mem::take(&mut subscriber.fill_fetches) {
                self.abandon_request(fetch_id, code);
            }
        }
        let (context, output) = (&self.context, &mut self.output);
        self.receive
            .remove_request(context, output, request_id, code);
    }
}
