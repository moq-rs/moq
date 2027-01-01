//! Streams with a FETCH_HEADER that we read (11.4): the data of a FETCH, or a fill.
//!
//! The header only has a Request ID, so the session remembers which of its requests such a
//! stream may still come for.

use std::time::Instant;

use super::MoQSession;
use super::fetch::FetchData;
use super::streams::PeerStream;
use super::track_receive_state::{DataStream, Receiver};
use crate::codec::{EndOfRange, ObjectStreamItem};
use crate::{
    AbsoluteLocation, FetchParameters, FillParameters, GroupOrder, LocationFilter, MoQStatsEvent,
    RequestId, ResetStreamErrorCode, StreamId, SubscribeRange, TrackItem, to_fetch_range,
};

/// One that may come.
#[derive(Debug, Clone, Copy)]
pub(super) struct ExpectedFetch {
    /// The request that it ends with: a FETCH, or the subscription of a fill.
    owner: RequestId,
    /// The request that gets the objects.
    pub(super) receiver: RequestId,
    kind: FetchKind,
    group_order: Option<GroupOrder>,
    /// What a fill asked for. `None`: the filter of the subscription.
    filter: Option<LocationFilter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchKind {
    Fetch,
    Fill { update: Option<RequestId> },
}

impl ExpectedFetch {
    pub(super) fn fetch(request_id: RequestId, group_order: Option<GroupOrder>) -> Self {
        Self {
            owner: request_id,
            receiver: request_id,
            kind: FetchKind::Fetch,
            group_order,
            filter: None,
        }
    }

    pub(super) fn fill(
        request_id: RequestId,
        update: Option<RequestId>,
        fill: &FillParameters,
    ) -> Self {
        Self {
            owner: request_id,
            receiver: request_id,
            kind: FetchKind::Fill { update },
            group_order: fill.group_order,
            filter: fill.filter,
        }
    }

    /// Of a FETCH that stands in for a fill.
    pub(super) fn fill_fetch(
        fetch_id: RequestId,
        subscription: RequestId,
        params: &FetchParameters,
    ) -> Self {
        Self {
            owner: fetch_id,
            receiver: subscription,
            kind: FetchKind::Fill { update: None },
            group_order: params.group_order,
            filter: params.filter,
        }
    }

    fn is_fill_fetch(&self) -> bool {
        self.owner != self.receiver
    }
}

impl MoQSession {
    pub(super) fn expect_fetch(&mut self, wire_id: u64, expected: ExpectedFetch) {
        self.expected_fetches.insert(wire_id, expected);
    }

    /// The request is over.
    pub(super) fn forget_expected_fetches(&mut self, request_id: RequestId) {
        self.expected_fetches
            .retain(|_, expected| expected.owner != request_id && expected.receiver != request_id);
    }

    /// The publisher opens no stream if there is nothing to fill (3.4).
    pub(super) fn forget_empty_fill(
        &mut self,
        request_id: RequestId,
        update: Option<RequestId>,
        largest: Option<AbsoluteLocation>,
    ) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let filter = request.settings.filter;
        self.expected_fetches.retain(|_, expected| {
            let is_this = expected.owner == request_id
                && expected.kind == FetchKind::Fill { update }
                && largest.is_some();
            !is_this || to_fetch_range(expected.filter.unwrap_or(filter), largest).is_some()
        });
    }

    /// `false`: nobody wants it.
    pub(super) fn start_fetch_stream(
        &mut self,
        stream_id: StreamId,
        stream: &mut DataStream,
        expected: ExpectedFetch,
    ) -> bool {
        let is_known = match expected.kind {
            FetchKind::Fill { .. } if !expected.is_fill_fetch() => {
                self.count_stream(stream_id, expected.receiver)
            }
            _ => match self.requests.fetch(expected.owner) {
                Some(fetch) if fetch.data == FetchData::NotBegun => {
                    fetch.data = FetchData::Open(stream_id);
                    true
                }
                _ => false,
            },
        };
        if !is_known {
            return false;
        }
        if expected.is_fill_fetch()
            && let Some(subscriber) = self.requests.subscriber(expected.receiver)
        {
            // PUBLISH_DONE of draft 18 does not count it.
            subscriber.open_streams.insert(stream_id);
        }
        // The answer may say the group order of the track, and where a fill ends. A FETCH needs
        // none of that, and its publisher may send the answer last.
        let is_accepted = |request: &super::Request| request.accepted;
        stream.is_held = expected.kind != FetchKind::Fetch
            && !self
                .requests
                .get(expected.receiver)
                .is_some_and(is_accepted);
        if !stream.is_held {
            self.begin_fetch_receiver(stream_id, stream, expected);
        }
        true
    }

    fn begin_fetch_receiver(
        &mut self,
        stream_id: StreamId,
        stream: &mut DataStream,
        expected: ExpectedFetch,
    ) {
        let Some(request) = self.requests.get(expected.receiver) else {
            return;
        };
        let mut group_order = expected.group_order;
        if let Some(subscriber) = request.subscriber() {
            group_order = group_order
                .or(request.settings.group_order)
                .or(subscriber.default_group_order);
            if expected.is_fill_fetch() {
                let filter = expected.filter.unwrap_or(request.settings.filter);
                let range = to_fetch_range(filter, subscriber.largest);
                // A joining FETCH begins with a whole group, a fill with an object.
                stream.takes = Some(range.unwrap_or(NOTHING));
            }
        }
        stream
            .codec
            .set_group_order(group_order.unwrap_or_default());
        let data_stream_id = stream.data_stream_id;
        stream.receivers.push(Receiver {
            request_id: expected.receiver,
            takes_object: false,
        });
        let item = match expected.kind {
            FetchKind::Fetch => TrackItem::BeginFetch { data_stream_id },
            FetchKind::Fill { update } => TrackItem::BeginFill {
                data_stream_id,
                update,
            },
        };
        self.deliver(Some((stream_id, stream)), expected.receiver, item);
        self.stats(expected.receiver, MoQStatsEvent::FetchBegin);
    }

    /// The bytes of a fill stay as they are until we know the group order.
    pub(super) fn hold_unread(&mut self, stream: &mut DataStream) {
        let unread = stream.codec.buffered();
        let new = unread - stream.unread;
        stream.unread = unread;
        stream.bytes += new;
        self.received_bytes += new;
        self.output.set_unread(self.received_bytes);
    }

    /// The subscription is accepted.
    pub(super) fn release_fill_streams(&mut self, request_id: RequestId) {
        for stream_id in self.open_data_streams(request_id) {
            let Some(PeerStream::Data(stream)) = self.peer_streams.get(&stream_id) else {
                continue;
            };
            let Some(expected) = stream.fetch().filter(|_| stream.is_held) else {
                continue;
            };
            let Some(mut stream) = self.take_data_stream(stream_id) else {
                continue;
            };
            stream.is_held = false;
            let unread = std::mem::take(&mut stream.unread);
            stream.bytes -= unread;
            self.received_bytes -= unread;
            self.output.set_unread(self.received_bytes);
            self.begin_fetch_receiver(stream_id, &mut stream, expected);
            self.decode_data_stream(stream_id, stream, None);
        }
        self.resume_data_streams();
    }

    pub(super) fn deliver_fetch_item(
        &mut self,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
        at: Instant,
    ) {
        let data_stream_id = stream.data_stream_id;
        let takes = stream.takes;
        let Some(receiver) = stream.receivers.first_mut() else {
            return;
        };
        let request_id = receiver.request_id;
        let item = match item {
            ObjectStreamItem::Object { header, length } => {
                let location = AbsoluteLocation::new(header.group, header.id);
                receiver.takes_object = takes.is_none_or(|range| range.contains(location));
                if !receiver.takes_object {
                    return;
                }
                TrackItem::BeginObject {
                    data_stream_id,
                    header,
                    length,
                    at,
                }
            }
            ObjectStreamItem::Payload(payload) => {
                if !receiver.takes_object {
                    return;
                }
                TrackItem::ObjectPayload {
                    data_stream_id,
                    payload,
                }
            }
            ObjectStreamItem::EndOfRange { kind, mut end } => {
                if let Some(range) = takes {
                    if end < range.start {
                        return;
                    }
                    end = end.min(range.end);
                }
                match kind {
                    EndOfRange::NonExistent => TrackItem::EndOfNonExistentRange {
                        data_stream_id,
                        end,
                    },
                    EndOfRange::Unknown => TrackItem::EndOfUnknownRange {
                        data_stream_id,
                        end,
                    },
                    EndOfRange::TimedOut => TrackItem::EndOfTimedOutRange {
                        data_stream_id,
                        end,
                    },
                }
            }
            ObjectStreamItem::Header(_) => return,
        };
        self.deliver(Some((stream_id, stream)), request_id, item);
    }

    /// The last item is on its way to the application.
    pub(super) fn on_fetch_stream_ended(&mut self, stream_id: StreamId, expected: ExpectedFetch) {
        if let Some(subscriber) = self.requests.subscriber(expected.receiver) {
            subscriber.open_streams.remove(&stream_id);
        }
        match expected.kind {
            FetchKind::Fetch => self.on_fetch_data_ended(expected.owner),
            FetchKind::Fill { .. } => self.on_fill_ended(expected.owner, expected.receiver),
        }
    }

    /// A stream that never came. It begins and ends at once.
    pub(super) fn deliver_failed(
        &mut self,
        request_id: RequestId,
        begin: TrackItem,
        code: ResetStreamErrorCode,
    ) {
        if let Some(data_stream_id) = begin.data_stream_id() {
            let reset = TrackItem::Reset {
                data_stream_id,
                code,
            };
            self.deliver(None, request_id, begin);
            self.deliver(None, request_id, reset);
        }
    }

    /// `false`: for the application, it has not begun, or it has ended.
    pub(super) fn reset_receiver(
        &mut self,
        stream_id: StreamId,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) -> bool {
        let Some(PeerStream::Data(stream)) = self.peer_streams.get_mut(&stream_id) else {
            return false;
        };
        let is_receiver = |receiver: &Receiver| receiver.request_id == request_id;
        let Some(index) = stream.receivers.iter().position(is_receiver) else {
            return false;
        };
        stream.receivers.remove(index);
        let item = TrackItem::Reset {
            data_stream_id: stream.data_stream_id,
            code,
        };
        self.deliver(None, request_id, item);
        true
    }
}

/// Contains no location.
const NOTHING: SubscribeRange = SubscribeRange {
    start: AbsoluteLocation::new(u64::MAX, u64::MAX),
    end: AbsoluteLocation::MIN,
};
