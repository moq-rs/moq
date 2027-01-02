//! Fills: what was published before a subscription, on a stream of its own (3.4).
//!
//! Draft 18 has no fills. There, a FETCH next to the SUBSCRIBE does the same (10.12.2), and
//! the application does not see the difference. That FETCH is in `MoQSession::requests`
//! like any other, under a name that the application never gets.

use super::bidi_stream_control::{Request, Track, TrackSettings};
use super::fetch::{FetchReceiveState, to_reset_code};
use super::receive_streams::{ExpectedFetch, FetchData};
use super::request_stream::RequestStream;
use super::send_streams::FetchStream;
use super::{MoQSession, api_error};
use crate::code::{RequestErrorCode, ResetStreamErrorCode};
use crate::compat18::{FetchType, JoiningStart, fill_to_18, fills_are_fetches};
use crate::filter::{LocationFilter, RangeFilters, SubscribeRange, to_fetch_range};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{Fetch, RequestError, SubscribeRequest};
use crate::object::{DataStreamId, TrackItem};
use crate::parameter::{FetchParameters, FillParameters, GroupOrder};
use crate::timers::TimerId;
use crate::track::AbsoluteLocation;
use crate::{Error, RequestId};

/// The oldest one has waited in vain.
const MAX_REQUESTED_FILLS: usize = 64;

/// A fill that the subscriber has asked for, and that has not begun.
#[derive(Debug)]
pub(super) struct RequestedFill {
    /// The REQUEST_UPDATE that asked. `None`: it was the SUBSCRIBE.
    update: Option<RequestId>,
    /// Its Request ID on the wire.
    wire_id: u64,
    range: SubscribeRange,
    range_filters: RangeFilters,
    priority: Option<u8>,
    group_order: Option<GroupOrder>,
}

/// How a fill of ours goes out.
#[derive(Debug)]
pub(super) enum FillPlan {
    /// In the SUBSCRIBE.
    Parameter(FillParameters),
    /// As a FETCH right behind it.
    Join(JoiningStart, Fetch),
    /// As a FETCH after SUBSCRIBE_OK. The peer may take streams in any order, and a FETCH that
    /// it handles before the SUBSCRIBE could end too early.
    AfterOk(Fetch),
}

impl MoQSession {
    // --- We ask for a fill

    /// Takes the fill out of the message if the draft does not have it. `None`: there is
    /// nothing to do.
    pub(super) fn plan_fill(
        &self,
        subscribe: &mut SubscribeRequest,
    ) -> Result<Option<FillPlan>, Error> {
        let params = &mut subscribe.params;
        let Some(fill) = params.fill.take() else {
            return Ok(None);
        };
        if !fills_are_fetches(self.context.version()) {
            params.fill = Some(fill.clone());
            return Ok(Some(FillPlan::Parameter(fill)));
        }
        if params.forward == Some(false) {
            return Err(Error::NotSupported("a fill of a paused subscription"));
        }
        let filter = fill.filter.or(params.filter);
        let filter = filter.unwrap_or(LocationFilter::None);
        let fetch = Fetch {
            full_track_name: subscribe.full_track_name.clone(),
            params: FetchParameters {
                filter: Some(filter),
                priority: fill.priority.or(params.priority),
                group_order: fill.group_order.or(params.group_order),
                fill_timeout: fill.fill_timeout,
                auth_tokens: params.auth_tokens.clone(),
                ..FetchParameters::default()
            },
        };
        Ok(fill_to_18(filter).map(|fetch_type| match fetch_type {
            FetchType::Joining(start) => FillPlan::Join(start, fetch),
            FetchType::Standalone { .. } => FillPlan::AfterOk(fetch),
        }))
    }

    /// The SUBSCRIBE is out. `joining`: the FETCH that belongs to it, encoded.
    pub(super) fn start_fill(
        &mut self,
        request_id: RequestId,
        wire_id: u64,
        plan: FillPlan,
        joining: Option<bytes::Bytes>,
    ) {
        match (plan, joining) {
            (FillPlan::Parameter(fill), _) => {
                self.receive
                    .expect_fetch(wire_id, ExpectedFetch::fill(request_id, None, &fill));
            }
            (FillPlan::Join(_, fetch), Some(message)) => {
                let fetch_id = self.add_fill_fetch(request_id, &fetch, message);
                if let Some(state) = self.requests.fetch(fetch_id) {
                    state.instead_of_joining = Some(Box::new(fetch));
                }
            }
            (FillPlan::Join(..), None) => {}
            (FillPlan::AfterOk(fetch), _) => {
                if let Some(subscriber) = self.requests.subscriber(request_id) {
                    subscriber.fill_after_ok = Some(fetch);
                }
            }
        }
    }

    pub(super) fn encode_joining_fetch(
        &self,
        plan: &FillPlan,
    ) -> Result<Option<bytes::Bytes>, Error> {
        let FillPlan::Join(start, fetch) = plan else {
            return Ok(None);
        };
        let mut params = fetch.params.clone();
        params.filter = None;
        let frame = Frame::JoiningFetch {
            // The SUBSCRIBE goes first.
            request_id: self.requests.next_wire_id() + 2,
            joining_request_id: self.requests.next_wire_id(),
            start: *start,
            params,
        };
        self.encode(StreamContext::None, frame).map(Some)
    }

    fn add_fill_fetch(
        &mut self,
        subscription: RequestId,
        fetch: &Fetch,
        message: bytes::Bytes,
    ) -> RequestId {
        let wire_id = self.requests.next_wire_id();
        // The session names the requests of the peer, and counts from the other end.
        let request_id = RequestId::Peer(u64::MAX - wire_id);
        let request = Request::new(
            self.context.now(),
            FrameType::Fetch,
            fetch.full_track_name.clone(),
            RequestStream::waiting(),
            TrackSettings::from_fetch(&fetch.params),
            Track::Fetch(FetchReceiveState {
                fill_of: Some(subscription),
                ..FetchReceiveState::default()
            }),
        );
        let expected = ExpectedFetch::fill_fetch(request_id, subscription, &fetch.params);
        self.receive.expect_fetch(wire_id, expected);
        if let Some(subscriber) = self.requests.subscriber(subscription) {
            subscriber.fill_fetches.insert(request_id);
        }
        self.add_our_request(request_id, request, message);
        request_id
    }

    /// The subscription is accepted, so its fills can be read.
    pub(super) fn release_fills(&mut self, request_id: RequestId) {
        let Some(subscriber) = self.requests.subscriber(request_id) else {
            return;
        };
        let largest = subscriber.largest;
        self.receive.forget_empty_fill(request_id, None, largest);
        let Some(subscriber) = self.requests.subscriber(request_id) else {
            return;
        };
        let failed = subscriber.failed_fill.take();
        let after_ok = subscriber.fill_after_ok.take();
        if let Some(code) = failed {
            self.fail_fill(request_id, code);
        }
        if let Some(fetch) = after_ok {
            self.fetch_fill(request_id, fetch, largest);
        }
        for stream_id in self.receive.held_fills(request_id) {
            let (context, output) = (&self.context, &mut self.output);
            let ended = self.receive.release_fill(context, output, stream_id);
            self.on_streams_read(ended);
        }
        self.receive
            .resume_data_streams(&self.context, &mut self.output);
    }

    /// `largest`: what SUBSCRIBE_OK says. The subscription delivers what is behind it.
    fn fetch_fill(
        &mut self,
        subscription: RequestId,
        mut fetch: Fetch,
        largest: Option<AbsoluteLocation>,
    ) {
        let filter = fetch.params.filter.unwrap_or(LocationFilter::None);
        let Some(range) = to_fetch_range(filter, largest) else {
            return;
        };
        fetch.params.filter = Some(LocationFilter::AbsoluteRange {
            start: range.start,
            end: range.end,
        });
        let frame = Frame::Fetch {
            request_id: self.requests.next_wire_id(),
            fetch: fetch.clone(),
        };
        match self.encode(StreamContext::None, frame) {
            Ok(message) => {
                self.add_fill_fetch(subscription, &fetch, message);
            }
            Err(_) => self.fail_fill(subscription, ResetStreamErrorCode::INTERNAL_ERROR),
        }
    }

    /// The peer does not know the subscription. SUBSCRIBE and the FETCH are on two streams, so
    /// the subscription may have ended before the FETCH came. What it had to fill is still
    /// there, and a FETCH of its own can get it.
    fn fetch_instead_of_joining(&mut self, subscription: RequestId, fetch: Fetch) {
        let Some(request) = self.requests.get_mut(subscription) else {
            return;
        };
        let is_accepted = request.accepted;
        let Track::Subscriber(subscriber) = &mut request.track else {
            return;
        };
        if !is_accepted {
            // If it is refused, there is nothing to do.
            subscriber.fill_after_ok = Some(fetch);
            return;
        }
        let largest = subscriber.largest;
        let has_ended = subscriber.publish_done.is_some();
        self.fetch_fill(subscription, fetch, largest);
        if has_ended {
            // This one gets as much time as the first.
            let wait = self.context.settings().publish_done_stream_count_timeout;
            self.arm(TimerId::PublishDoneStreamCount(subscription), wait);
        }
    }

    /// The application waits for a fill that will not come.
    fn fail_fill(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        let is_accepted = request.accepted;
        let Track::Subscriber(subscriber) = &mut request.track else {
            return;
        };
        if !is_accepted {
            subscriber.failed_fill = Some(code);
        } else if subscriber.largest.is_some() {
            let begin = |data_stream_id| TrackItem::BeginFill {
                data_stream_id,
                update: None,
            };
            let (context, output) = (&self.context, &mut self.output);
            self.receive
                .deliver_failed(context, output, request_id, begin, code);
        }
    }

    /// REQUEST_ERROR to a FETCH that stands in for a fill. The caller removes the FETCH.
    pub(super) fn on_fill_fetch_error(
        &mut self,
        fetch_id: RequestId,
        subscription: RequestId,
        error: RequestError,
    ) {
        if error.error_code == RequestErrorCode::INVALID_JOINING_REQUEST_ID
            && self.receive.fetch(fetch_id) == Some(FetchData::NotBegun)
            && let Some(state) = self.requests.fetch(fetch_id)
            && let Some(fetch) = state.instead_of_joining.take()
        {
            self.receive.end_fetch(fetch_id);
            // Before the first one ends, because PUBLISH_DONE may only wait for that.
            self.fetch_instead_of_joining(subscription, *fetch);
        }
        if error.error_code == RequestErrorCode::INVALID_RANGE {
            // There is nothing to fill. Then a fill has no stream.
            if self.receive.fetch(fetch_id) == Some(FetchData::NotBegun) {
                self.receive.end_fetch(fetch_id);
            }
        }
        self.on_fill_fetch_failed(fetch_id, subscription, to_reset_code(error.error_code));
    }

    /// The subscription goes on.
    pub(super) fn on_fill_fetch_failed(
        &mut self,
        fetch_id: RequestId,
        subscription: RequestId,
        code: ResetStreamErrorCode,
    ) {
        let Some(data) = self.receive.end_fetch(fetch_id) else {
            return;
        };
        match data {
            FetchData::NotBegun => self.fail_fill(subscription, code),
            FetchData::Open(stream_id) => {
                let (context, output) = (&self.context, &mut self.output);
                let has_begun =
                    self.receive
                        .reset_receiver(context, output, stream_id, subscription, code);
                self.receive
                    .stop_data_stream(context, output, stream_id, code);
                if !has_begun {
                    self.fail_fill(subscription, code);
                }
                self.receive.forget_stream(subscription, stream_id);
            }
            FetchData::Ended => {}
        }
        self.end_fill_fetch(fetch_id, subscription);
    }

    fn end_fill_fetch(&mut self, fetch_id: RequestId, subscription: RequestId) {
        if let Some(subscriber) = self.requests.subscriber(subscription) {
            subscriber.fill_fetches.remove(&fetch_id);
        }
        // PUBLISH_DONE may have waited for the fill.
        self.check_publish_done(subscription);
    }

    /// The last item is on its way to the application.
    pub(super) fn on_fill_ended(&mut self, fetch_id: RequestId, subscription: RequestId) {
        if fetch_id == subscription {
            self.check_publish_done(subscription);
        } else {
            self.on_fetch_data_ended(fetch_id);
            self.end_fill_fetch(fetch_id, subscription);
        }
    }

    /// PUBLISH_DONE was there long ago. What has not begun will not come.
    pub(super) fn give_up_fill_fetches(&mut self, request_id: RequestId) {
        let Some(subscriber) = self.requests.subscriber(request_id) else {
            return;
        };
        for fetch_id in subscriber.fill_fetches.clone() {
            if self.receive.fetch(fetch_id) == Some(FetchData::NotBegun) {
                let code = ResetStreamErrorCode::CANCELLED;
                self.on_fill_fetch_failed(fetch_id, request_id, code);
                self.abandon_request(fetch_id, code);
            }
        }
    }

    // --- We are asked for a fill

    /// The request that asks for it is accepted. `largest`: what the answer says.
    pub(super) fn note_requested_fill(
        &mut self,
        request_id: RequestId,
        update: Option<RequestId>,
        wire_id: u64,
        fill: &FillParameters,
        largest: Option<AbsoluteLocation>,
    ) {
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        let filter = fill.filter.unwrap_or(request.settings.filter);
        // They were checked when the message came.
        let range_filters = request.settings.range_filters.of_fill(fill);
        // 3.4.1: a paused subscription has no fill.
        if request.settings.forward
            && let Some(range) = to_fetch_range(filter, largest)
            && let Track::Publisher(publisher) = &mut request.track
        {
            // An application that begins none of them must not fill our memory.
            if publisher.requested_fills.len() >= MAX_REQUESTED_FILLS {
                publisher.requested_fills.remove(0);
            }
            publisher.requested_fills.push(RequestedFill {
                update,
                wire_id,
                range,
                range_filters: range_filters.unwrap_or_default(),
                priority: fill.priority,
                group_order: fill.group_order,
            });
        }
    }

    pub(super) fn begin_fill(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        update: Option<RequestId>,
    ) -> Result<(), Error> {
        let name = (request_id, data_stream_id);
        let request = self.requests.get_mut(request_id).ok_or(Error::UnknownId)?;
        let Track::Publisher(publisher) = &mut request.track else {
            return Err(Error::UnknownId);
        };
        if self.send.contains(name) {
            return Err(Error::IdInUse);
        }
        let requested = publisher.requested_fills.iter();
        let Some(index) = requested
            .map(|fill| fill.update)
            .position(|asked| asked == update)
        else {
            return Err(api_error(
                "no fill was asked for, or there is nothing to fill",
            ));
        };
        self.send.check_room_for_stream(&self.context)?;
        let fill = publisher.requested_fills.remove(index);
        let order_of_subscription = publisher.group_order(&request.settings);
        let group_order = fill.group_order.unwrap_or(order_of_subscription);
        let kind = FetchStream {
            is_fill: true,
            in_other_order: group_order != order_of_subscription,
            range: Some(fill.range),
            group_order,
            priority: fill.priority,
            reset: None,
        };
        self.add_fetch_stream(name, fill.wire_id, kind, fill.range_filters);
        Ok(())
    }
}
