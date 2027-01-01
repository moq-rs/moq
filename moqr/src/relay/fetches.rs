//! FETCHes and fills: from the cache as far as it goes, and the rest from the publisher (3.2.3).

use std::time::Duration;

use moqp::{
    AbsoluteLocation, Command, ControlMessage, DataStreamId, Error, Fetch, FetchOk,
    FlowControlState, FullTrackName, GroupOrder, LocationFilter, MoQPublishError, RequestError,
    RequestErrorCode, RequestId, ResetStreamErrorCode, SubscribeRange, TrackData, TrackItem,
    TrackStatusOk, to_fetch_range,
};

use super::item_queue::ItemQueue;
use super::{
    MoQRelay, Reader, Request, RequestKey, SessionId, StatusFor, TimerId, TrackId, cancelled,
};
use crate::SubscriberId;
use crate::cache::{CacheStep, unknown_from};
use crate::location_ranges::{END, FetchCursor, end_of_group, last_in, range};

/// Cached payloads go out in pieces of this size, so that no stream takes too much at once.
const PIECE_BYTES: usize = 16 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FetchId(u64);

impl FetchId {
    /// Fills share a subscription with the streams of the forwarder, so their names must differ.
    const MARK: u64 = 1 << 63;

    fn stream(self) -> DataStreamId {
        DataStreamId::new(self.0 | Self::MARK)
    }

    pub(super) fn of_stream(stream: DataStreamId) -> Option<Self> {
        (stream.0 & Self::MARK != 0).then_some(Self(stream.0 & !Self::MARK))
    }
}

/// Who gets the objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Fetch,
    Fill {
        track: TrackId,
        subscriber: SubscriberId,
        update: Option<RequestId>,
    },
}

/// Why nobody asks the publisher any more. The rest comes from the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GivenUp {
    Failed,
    TimedOut,
}

/// One FETCH of a subscriber, or one fill.
#[derive(Debug)]
pub(super) struct FetchState {
    key: RequestKey,
    target: Target,
    name: FullTrackName,
    filter: LocationFilter,
    order: GroupOrder,
    /// What the subscriber does not have yet. `None`: only the publisher knows the end.
    cursor: Option<FetchCursor>,
    /// FETCH_OK is out. A fill needs none.
    is_answered: bool,
    has_begun: bool,
    pub(super) is_blocked: bool,
    /// For the subscriber.
    queue: ItemQueue,
    upstream: Option<Upstream>,
    /// Publishers that have refused.
    failed: Vec<SessionId>,
    given_up: Option<GivenUp>,
    /// The end is in the queue.
    is_done: bool,
}

/// A FETCH of ours, for a part of it.
#[derive(Debug)]
struct Upstream {
    key: RequestKey,
    /// The part. `None`: the answer will tell.
    cursor: Option<FetchCursor>,
    /// The end in its answer. Behind that, the publisher does not say that nothing is there.
    end: Option<AbsoluteLocation>,
    /// What came before its answer, while the part is not known.
    early: ItemQueue,
    is_blocked: bool,
    /// Payload bytes that the current object still needs, and whether somebody wants them.
    missing: u64,
    is_skipping: bool,
}

impl FetchState {
    /// What waits for the subscriber, and for the answer of the publisher.
    pub(super) fn buffered_bytes(&self) -> usize {
        let early = self.upstream.as_ref().map(|upstream| &upstream.early);
        self.queue.bytes() + early.map_or(0, ItemQueue::bytes)
    }

    #[cfg(test)]
    pub(super) fn counted_bytes(&self) -> usize {
        let early = self.upstream.as_ref().map(|upstream| &upstream.early);
        self.queue.counted_bytes() + early.map_or(0, ItemQueue::counted_bytes)
    }

    /// Nobody can tell about these.
    fn give_up_range(&mut self, id: FetchId, part: SubscribeRange, why: GivenUp) {
        let data_stream_id = id.stream();
        let end = last_in(part, self.order);
        self.queue.push(match why {
            GivenUp::Failed => TrackItem::EndOfUnknownRange {
                data_stream_id,
                end,
            },
            GivenUp::TimedOut => TrackItem::EndOfTimedOutRange {
                data_stream_id,
                end,
            },
        });
        if let Some(cursor) = &mut self.cursor {
            cursor.pass_range(part);
        }
    }

    /// Whether the subscriber has a part of an object.
    fn is_in_object(&self) -> bool {
        let upstream = self.upstream.as_ref();
        upstream.is_some_and(|upstream| upstream.missing > 0 && !upstream.is_skipping)
    }
}

/// Whether it selects the same, whatever is published.
fn is_absolute(filter: LocationFilter) -> bool {
    !matches!(
        filter,
        LocationFilter::RelativeStart(_) | LocationFilter::NextObject
    )
}

/// What is left of a part from here on, for `pass_range`.
fn rest_of(cursor: &FetchCursor) -> Option<SubscribeRange> {
    let at = cursor.next()?;
    let all = cursor.range();
    Some(match cursor.order() {
        GroupOrder::NewestFirst if at.group != all.start.group => {
            range(all.start, all.end.min(end_of_group(at.group)))
        }
        GroupOrder::NewestFirst => range(at, all.end.min(end_of_group(at.group))),
        _ => range(at, all.end),
    })
}

impl MoQRelay {
    // --- From the subscriber

    pub(super) fn on_fetch(&mut self, key: RequestKey, request: Fetch) {
        let name = request.full_track_name;
        let params = request.params;
        let filter = params.filter.unwrap_or(LocationFilter::None);
        let order = params.group_order.unwrap_or_default();
        let live = self.track_named(&name).filter(|(_, track)| track.is_live());
        let live = live.and_then(|(_, track)| Some(track.forwarder.as_ref()?.largest()));
        let selected = match live {
            Some(largest) => match to_fetch_range(filter, largest) {
                Some(range) => Some(range),
                None => {
                    let reason = "nothing is published there";
                    return self
                        .peers
                        .reject(key, RequestErrorCode::INVALID_RANGE, reason);
                }
            },
            None => self.cached_range(&name, filter),
        };
        let state = FetchState {
            key,
            target: Target::Fetch,
            name,
            filter,
            order,
            cursor: selected.map(|range| FetchCursor::new(range, order)),
            is_answered: false,
            has_begun: false,
            is_blocked: false,
            queue: ItemQueue::default(),
            upstream: None,
            failed: Vec::new(),
            given_up: None,
            is_done: false,
        };
        let id = FetchId(self.next_id());
        self.peers.set_request(key, Request::Fetch(id));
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
        let Some(name) = self.tracks.get(&track).map(|track| track.name.clone()) else {
            return;
        };
        let Some(state) = self.subscriber_mut(track, subscriber) else {
            return;
        };
        state.fills += 1;
        let state = FetchState {
            key: state.key,
            target: Target::Fill {
                track,
                subscriber,
                update,
            },
            name,
            filter: LocationFilter::None,
            order,
            cursor: Some(FetchCursor::new(selected, order)),
            is_answered: true,
            has_begun: false,
            is_blocked: false,
            queue: ItemQueue::default(),
            upstream: None,
            failed: Vec::new(),
            given_up: None,
            is_done: false,
        };
        let id = FetchId(self.next_id());
        self.start(id, state, timeout);
    }

    /// `timeout`: how long all the publishers may take together. `None`: as long as they like.
    fn start(&mut self, id: FetchId, mut state: FetchState, timeout: Option<Duration>) {
        if timeout == Some(Duration::ZERO) {
            state.given_up = Some(GivenUp::TimedOut);
        }
        let at = timeout.and_then(|timeout| self.now().checked_add(timeout));
        self.timers.arm(TimerId::Fetch(id), at);
        let is_known = state.cursor.is_some();
        self.fetches.insert(id, state);
        if is_known {
            self.advance_fetch(id);
        } else {
            self.fetch_upstream(id, None);
        }
    }

    /// The subscriber does not want it any more, or its subscription is gone.
    pub(super) fn remove_fetch(&mut self, id: FetchId) {
        let Some(state) = self.fetches.remove(&id) else {
            return;
        };
        self.timers.arm(TimerId::Fetch(id), None);
        self.waiting_for_live.remove(&id);
        if let Some(cache) = &mut self.cache {
            cache.end_fetched(&state.name, id.0);
        }
        if let Some(upstream) = state.upstream {
            self.peers.remove_request(upstream.key);
            self.peers
                .command(upstream.key.0, cancelled(upstream.key.1));
        }
        if let Target::Fill {
            track, subscriber, ..
        } = state.target
        {
            self.fill_ended(track, subscriber);
        }
    }

    pub(super) fn remove_fills(&mut self, of_track: TrackId, id: SubscriberId) {
        let fills = self.fetches.iter().filter(|(_, state)| {
            matches!(state.target, Target::Fill { track, subscriber, .. }
                if track == of_track && subscriber == id)
        });
        for fill in fills.map(|(id, _)| *id).collect::<Vec<_>>() {
            self.remove_fetch(fill);
        }
    }

    // --- To the subscriber

    pub(super) fn read_fetch(&mut self, id: FetchId) -> Option<TrackData> {
        let state = self.fetches.get_mut(&id)?;
        let key = state.key;
        if state.is_blocked || !state.is_answered {
            return None;
        }
        if state.queue.is_empty() && !state.is_done {
            // It may be in the middle of the cache.
            self.advance_fetch(id);
        }
        let state = self.fetches.get_mut(&id)?;
        if state.queue.is_empty() {
            return None;
        }
        if !state.has_begun {
            state.has_begun = true;
            state.is_blocked = true;
            let data_stream_id = id.stream();
            let item = match state.target {
                Target::Fetch => TrackItem::BeginFetch { data_stream_id },
                Target::Fill { update, .. } => TrackItem::BeginFill {
                    data_stream_id,
                    update,
                },
            };
            return Some(TrackData::new(key.1, item));
        }
        let item = state.queue.pop()?;
        self.resume_upstream(id);
        if let TrackItem::EndOfFetch { .. } | TrackItem::Reset { .. } = &item {
            let target = self.fetches.get(&id).map(|state| state.target);
            if let Some(Target::Fetch) = target {
                self.peers.remove_request(key);
            }
            self.remove_fetch(id);
        }
        Some(TrackData::new(key.1, item))
    }

    /// Goes on as far as it can: with what the cache has, until it needs the publisher.
    fn advance_fetch(&mut self, id: FetchId) {
        let now = self.now();
        loop {
            let max = self.settings.max_fetch_bytes;
            let Some(state) = self.fetches.get_mut(&id) else {
                return;
            };
            if state.is_done || state.upstream.is_some() {
                return;
            }
            // Without an answer, the subscriber does not read, and nothing would ever go on.
            if state.is_answered && state.queue.bytes() >= max / 2 {
                return;
            }
            let Some(cursor) = &mut state.cursor else {
                return;
            };
            let step = match &mut self.cache {
                Some(cache) => cache.read(&state.name, cursor, now),
                None => cursor.next().map_or(CacheStep::End, |at| {
                    CacheStep::Unknown(unknown_from(cursor, at, None, None))
                }),
            };
            match step {
                CacheStep::Object(object) => {
                    let data_stream_id = id.stream();
                    cursor.pass(AbsoluteLocation::new(object.header.group, object.header.id));
                    state.queue.push(TrackItem::BeginObject {
                        data_stream_id,
                        header: object.header,
                        length: object.payload.len() as u64,
                        at: object.at,
                    });
                    let mut rest = object.payload;
                    while !rest.is_empty() {
                        let payload = rest.split_to(rest.len().min(PIECE_BYTES));
                        state.queue.push(TrackItem::ObjectPayload {
                            data_stream_id,
                            payload,
                        });
                    }
                    self.accept_fetch(id, None);
                }
                CacheStep::InProgress => {
                    if state.given_up == Some(GivenUp::TimedOut) {
                        let Some(at) = cursor.next() else {
                            return;
                        };
                        state.give_up_range(id, range(at, at), GivenUp::TimedOut);
                        continue;
                    }
                    self.waiting_for_live.insert(id);
                    return self.accept_fetch(id, None);
                }
                CacheStep::Unknown(part) => match state.given_up {
                    Some(why) if state.is_answered || why == GivenUp::TimedOut => {
                        state.give_up_range(id, part, why);
                        self.accept_fetch(id, None);
                    }
                    _ => return self.fetch_upstream(id, Some(part)),
                },
                CacheStep::End => {
                    let data_stream_id = id.stream();
                    state.queue.push(TrackItem::EndOfFetch { data_stream_id });
                    state.is_done = true;
                    self.accept_fetch(id, None);
                }
            }
            self.mark_fetch(id);
        }
    }

    fn mark_fetch(&mut self, id: FetchId) {
        if let Some(state) = self.fetches.get(&id) {
            self.peers.mark_ready(state.key.0, Reader::Fetch(id));
        }
    }

    /// Sends FETCH_OK if it is not out yet. `ok`: the one of the publisher, if it has just come.
    fn accept_fetch(&mut self, id: FetchId, ok: Option<&FetchOk>) {
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        let (Some(cursor), Target::Fetch) = (&state.cursor, state.target) else {
            return;
        };
        if std::mem::replace(&mut state.is_answered, true) {
            return;
        }
        let end = cursor.range().end;
        let (key, name) = (state.key, state.name.clone());
        let cache = self.cache.as_ref();
        let is_end = ok.is_some_and(|ok| ok.end_of_track && ok.end_location == end)
            || cache.is_some_and(|cache| cache.is_end_of_track(&name, end));
        let mut answer = FetchOk::new(end, is_end);
        let track = self.track_named(&name);
        let forwarder = track.and_then(|(_, track)| track.forwarder.as_ref());
        answer.extensions = match (ok, forwarder) {
            (Some(ok), _) => ok.extensions.clone(),
            (None, Some(forwarder)) => forwarder.extensions().clone(),
            (None, None) => cache
                .map(|cache| cache.extensions(&name))
                .unwrap_or_default(),
        };
        self.peers.answer(key, ControlMessage::FetchOk(answer));
        self.mark_fetch(id);
    }

    /// Before FETCH_OK, there is an answer. Later, or for a fill, the stream has to tell (3.4.1).
    fn fail_fetch(&mut self, id: FetchId, error: RequestError) {
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        if !state.is_answered {
            let key = state.key;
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
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        state.queue.take();
        state.queue.push(TrackItem::Reset {
            data_stream_id: id.stream(),
            code,
        });
        state.is_done = true;
        // Nothing holds up a reset, once the subscriber knows the stream.
        state.is_blocked = false;
        let upstream = state.upstream.take();
        self.drop_upstream(upstream);
        self.mark_fetch(id);
    }

    fn drop_upstream(&mut self, upstream: Option<Upstream>) {
        if let Some(upstream) = upstream {
            self.peers.remove_request(upstream.key);
            self.peers
                .command(upstream.key.0, cancelled(upstream.key.1));
        }
    }

    // --- To the publisher

    /// Asks for a part. `None`: for all that the subscriber wants, because nobody here knows how
    /// much that is.
    fn fetch_upstream(&mut self, id: FetchId, part: Option<SubscribeRange>) {
        let Some(state) = self.fetches.get(&id) else {
            return;
        };
        if state.given_up == Some(GivenUp::TimedOut) {
            let error = RequestError::new(RequestErrorCode::TIMEOUT, "the publisher is not asked");
            return self.fail_fetch(id, error);
        }
        let publishers = self.all_publishers_of(&state.name, state.key.0);
        let mut publishers = publishers.into_iter();
        let Some(publisher) = publishers.find(|publisher| !state.failed.contains(publisher)) else {
            let error = RequestError::new(
                RequestErrorCode::DOES_NOT_EXIST,
                "nobody publishes this track",
            );
            return self.give_up_fetch(id, error);
        };
        let mut request = Fetch::new(state.name.clone());
        request.params.filter = Some(match part {
            None => state.filter,
            Some(part) if part.end == END => LocationFilter::AbsoluteStart(part.start),
            Some(part) if part.end.object == u64::MAX => LocationFilter::AbsoluteStartGroupEnd {
                start: part.start,
                end_group: part.end.group,
            },
            Some(part) => LocationFilter::AbsoluteRange {
                start: part.start,
                end: part.end,
            },
        });
        request.params.group_order = Some(state.order);
        let order = state.order;
        let what = Request::UpstreamFetch(id);
        let request_id = self
            .peers
            .send_request(publisher, what, ControlMessage::Fetch(request));
        if let Some(state) = self.fetches.get_mut(&id) {
            state.upstream = Some(Upstream {
                key: (publisher, request_id),
                cursor: part.map(|part| FetchCursor::new(part, order)),
                end: None,
                early: ItemQueue::default(),
                is_blocked: false,
                missing: 0,
                is_skipping: false,
            });
        }
    }

    /// No publisher can tell more. If the subscriber has nothing yet, it hears why.
    fn give_up_fetch(&mut self, id: FetchId, error: RequestError) {
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        let is_fill = matches!(state.target, Target::Fill { .. });
        let has_nothing = !state.has_begun && state.queue.is_empty();
        if !state.is_answered || (is_fill && has_nothing) {
            return self.fail_fetch(id, error);
        }
        state.given_up.get_or_insert(GivenUp::Failed);
        self.advance_fetch(id);
    }

    pub(super) fn on_upstream_fetch_failed(&mut self, id: FetchId, error: RequestError) {
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        let is_in_object = state.is_in_object();
        let Some(upstream) = state.upstream.take() else {
            return;
        };
        state.failed.push(upstream.key.0);
        if let Some(cache) = &mut self.cache {
            cache.end_fetched(&state.name, id.0);
        }
        if is_in_object && state.is_answered {
            // The rest of the object does not come.
            return self.reset_fetch(id, ResetStreamErrorCode::UNKNOWN_OBJECT_STATUS);
        }
        if is_in_object {
            // The subscriber has read nothing yet, so the next publisher can begin again.
            state.queue.take();
            let whole = state.cursor.map(|cursor| cursor.range());
            state.cursor = whole.map(|range| FetchCursor::new(range, state.order));
        }
        let (name, asks) = (state.name.clone(), state.key.0);
        let failed = state.failed.clone();
        let mut others = self.all_publishers_of(&name, asks).into_iter();
        let has_another = others.any(|other| !failed.contains(&other));
        if has_another && error.error_code != RequestErrorCode::INVALID_RANGE {
            return self.retry_fetch(id);
        }
        self.give_up_fetch(id, error);
    }

    /// With another publisher.
    fn retry_fetch(&mut self, id: FetchId) {
        let state = self.fetches.get(&id);
        match state.map(|state| state.cursor.is_some()) {
            Some(true) => self.advance_fetch(id),
            Some(false) => self.fetch_upstream(id, None),
            None => {}
        }
    }

    /// Draft 18 can only ask for a range, so we first have to know where the track is.
    pub(super) fn on_fetch_not_supported(&mut self, key: RequestKey, error: Error) {
        let Some(Request::UpstreamFetch(id)) = self.peers.remove_request(key) else {
            return;
        };
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        state.upstream = None;
        let (name, asks) = (state.name.clone(), state.key.0);
        if is_absolute(state.filter) || !self.ask_status(&name, asks, StatusFor::Fetch(id)) {
            self.fail_fetch(id, error.into());
        }
    }

    pub(super) fn on_fetch_status(
        &mut self,
        id: FetchId,
        publisher: SessionId,
        answer: Result<TrackStatusOk, RequestError>,
    ) {
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        match answer {
            Ok(ok) => match to_fetch_range(state.filter, ok.largest) {
                Some(selected) => {
                    state.cursor = Some(FetchCursor::new(selected, state.order));
                    self.advance_fetch(id);
                }
                None => {
                    let reason = "nothing is published there";
                    let error = RequestError::new(RequestErrorCode::INVALID_RANGE, reason);
                    self.fail_fetch(id, error);
                }
            },
            Err(error) => {
                state.failed.push(publisher);
                self.fail_fetch(id, error);
            }
        }
    }

    // --- From the publisher

    pub(super) fn on_fetch_ok(&mut self, key: RequestKey, ok: FetchOk) {
        let Some(Request::UpstreamFetch(id)) = self.peers.request(key).cloned() else {
            return;
        };
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        let Some(upstream) = &mut state.upstream else {
            return;
        };
        if let Some(cache) = &mut self.cache {
            cache.set_extensions(&state.name, &ok.extensions);
        }
        upstream.end = Some(ok.end_location);
        if state.cursor.is_none() {
            let Some(selected) = to_fetch_range(state.filter, Some(ok.end_location)) else {
                let error = RequestError::new(RequestErrorCode::INVALID_RANGE, "nothing is there");
                // Its data may be on the way, or even have to wait.
                self.peers.remove_request(key);
                self.peers.command(key.0, cancelled(key.1));
                return self.on_upstream_fetch_failed(id, error);
            };
            let cursor = FetchCursor::new(selected, state.order);
            state.cursor = Some(cursor);
            upstream.cursor = Some(cursor);
        }
        let early = upstream.early.take();
        self.accept_fetch(id, Some(&ok));
        for item in early {
            self.on_fetched_item(id, key, item);
        }
        // Not all of it may be for the subscriber.
        self.resume_upstream(id);
    }

    pub(super) fn on_fetched_item(&mut self, id: FetchId, key: RequestKey, item: TrackItem) {
        let now = self.now();
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        let Some(upstream) = state.upstream.as_mut().filter(|u| u.key == key) else {
            return;
        };
        let Some(part) = &mut upstream.cursor else {
            upstream.early.push(item);
            return self.hold_upstream(id);
        };
        let stream = id.stream();
        match item {
            TrackItem::BeginObject {
                header, length, at, ..
            } => {
                let location = AbsoluteLocation::new(header.group, header.id);
                upstream.missing = length;
                upstream.is_skipping = !part.is_ahead(location);
                if upstream.is_skipping {
                    return; // Nobody has asked for it.
                }
                let gaps = part.gaps_before(Some(location));
                part.pass(location);
                if let Some(cursor) = &mut state.cursor {
                    cursor.pass(location);
                }
                let item = TrackItem::BeginObject {
                    data_stream_id: stream,
                    header,
                    length,
                    at,
                };
                if let Some(cache) = &mut self.cache {
                    for gap in gaps {
                        cache.found_missing(&state.name, gap);
                    }
                    if let Err(error) = cache.write_fetched(&state.name, id.0, &item, now) {
                        return self.on_malformed_fetch(id, &error);
                    }
                }
                state.queue.push(item);
            }
            TrackItem::ObjectPayload { payload, .. } => {
                upstream.missing = upstream.missing.saturating_sub(payload.len() as u64);
                if upstream.is_skipping {
                    return;
                }
                let item = TrackItem::ObjectPayload {
                    data_stream_id: stream,
                    payload,
                };
                if let Some(cache) = &mut self.cache
                    && let Err(error) = cache.write_fetched(&state.name, id.0, &item, now)
                {
                    return self.on_malformed_fetch(id, &error);
                }
                state.queue.push(item);
            }
            TrackItem::EndOfNonExistentRange { end, .. } => {
                if !part.is_ahead(end) && end != last_in(part.range(), part.order()) {
                    return;
                }
                let mut gaps = part.gaps_before(Some(end));
                gaps.push(range(end, end));
                pass_marker(part, end);
                if let Some(cursor) = &mut state.cursor {
                    pass_marker(cursor, end);
                }
                if let Some(cache) = &mut self.cache {
                    for gap in gaps {
                        cache.found_missing(&state.name, gap);
                    }
                }
                state.queue.push(TrackItem::EndOfNonExistentRange {
                    data_stream_id: stream,
                    end,
                });
            }
            TrackItem::EndOfUnknownRange { end, .. }
            | TrackItem::EndOfTimedOutRange { end, .. } => {
                pass_marker(part, end);
                if let Some(cursor) = &mut state.cursor {
                    pass_marker(cursor, end);
                }
                state.queue.push(match item {
                    TrackItem::EndOfTimedOutRange { .. } => TrackItem::EndOfTimedOutRange {
                        data_stream_id: stream,
                        end,
                    },
                    _ => TrackItem::EndOfUnknownRange {
                        data_stream_id: stream,
                        end,
                    },
                });
            }
            TrackItem::EndOfFetch { .. } => {
                let gaps = part.gaps_before(None);
                if let (Some(cache), Some(end)) = (&mut self.cache, upstream.end) {
                    for gap in gaps.into_iter().filter(|gap| gap.start <= end) {
                        cache.found_missing(&state.name, range(gap.start, gap.end.min(end)));
                    }
                }
                if let (Some(cursor), Some(rest)) = (&mut state.cursor, rest_of(part)) {
                    cursor.pass_range(rest);
                }
                // Its answer has been there before, or does not matter any more.
                self.end_upstream(id);
                return self.advance_fetch(id);
            }
            TrackItem::Reset { code, .. } => {
                let error_code = match code {
                    ResetStreamErrorCode::MALFORMED_TRACK => RequestErrorCode::MALFORMED_TRACK,
                    _ => RequestErrorCode::INTERNAL_ERROR,
                };
                let error = RequestError::new(error_code, "the publisher has reset its stream");
                self.peers.remove_request(key);
                return self.on_upstream_fetch_failed(id, error);
            }
            _ => return,
        }
        let is_late = state.given_up == Some(GivenUp::TimedOut);
        if is_late && !state.is_in_object() {
            let upstream = state.upstream.take();
            self.drop_upstream(upstream);
            self.advance_fetch(id);
        }
        self.mark_fetch(id);
        self.hold_upstream(id);
    }

    /// The subscriber reads more slowly than the publisher writes.
    fn hold_upstream(&mut self, id: FetchId) {
        let max = self.settings.max_fetch_bytes;
        let state = self.fetches.get(&id);
        if state.is_some_and(|state| state.buffered_bytes() >= max) {
            self.set_upstream_blocked(id, true);
        }
    }

    /// There is room again.
    fn resume_upstream(&mut self, id: FetchId) {
        let max = self.settings.max_fetch_bytes;
        let state = self.fetches.get(&id);
        if state.is_some_and(|state| state.buffered_bytes() < max / 2) {
            self.set_upstream_blocked(id, false);
        }
    }

    fn set_upstream_blocked(&mut self, id: FetchId, is_blocked: bool) {
        let state = self.fetches.get_mut(&id);
        if let Some(upstream) = state.and_then(|state| state.upstream.as_mut())
            && upstream.is_blocked != is_blocked
        {
            upstream.is_blocked = is_blocked;
            let (session_id, request_id) = upstream.key;
            let state = match is_blocked {
                true => FlowControlState::Blocked,
                false => FlowControlState::Unblocked,
            };
            self.peers
                .command(session_id, Command::FlowControl { request_id, state });
        }
    }

    fn end_upstream(&mut self, id: FetchId) {
        if let Some(state) = self.fetches.get_mut(&id)
            && let Some(upstream) = state.upstream.take()
        {
            // If FETCH_OK is still to come, nobody needs it.
            self.peers.remove_request(upstream.key);
            if let Some(cache) = &mut self.cache
                && let Some(state) = self.fetches.get(&id)
            {
                cache.end_fetched(&state.name, id.0);
            }
        }
    }

    fn on_malformed_fetch(&mut self, id: FetchId, error: &MoQPublishError) {
        if let Some(state) = self.fetches.get(&id) {
            let name = state.name.clone();
            self.on_malformed(&name, error);
        }
    }

    /// All of this track.
    pub(super) fn reset_fetches(&mut self, name: &FullTrackName, code: ResetStreamErrorCode) {
        let fetches = self.fetches.iter().filter(|(_, state)| state.name == *name);
        for id in fetches.map(|(id, _)| *id).collect::<Vec<_>>() {
            let error = RequestError::new(RequestErrorCode::MALFORMED_TRACK, "malformed track");
            match self.fetches.get(&id) {
                Some(state) if !state.is_answered => self.fail_fetch(id, error),
                _ => self.reset_fetch(id, code),
            }
        }
    }

    /// Something has happened to the subscription that they wait for.
    pub(super) fn retry_live_fetches(&mut self, name: &FullTrackName) {
        let waiting = self.waiting_for_live.iter().copied().filter(|id| {
            let state = self.fetches.get(id);
            state.is_none_or(|state| state.name == *name)
        });
        for id in waiting.collect::<Vec<_>>() {
            self.waiting_for_live.remove(&id);
            self.advance_fetch(id);
        }
    }

    // --- Time

    /// The publishers have had their time (9.20.16). What we have still goes out.
    pub(super) fn on_fetch_timeout(&mut self, id: FetchId) {
        let Some(state) = self.fetches.get_mut(&id) else {
            return;
        };
        if state.is_done {
            return;
        }
        state.given_up = Some(GivenUp::TimedOut);
        if state.is_in_object() {
            // After this object. It may be too large to come before the subscriber reads.
            return self.accept_fetch(id, None);
        }
        let upstream = state.upstream.take();
        let is_known = state.cursor.is_some();
        self.drop_upstream(upstream);
        self.waiting_for_live.remove(&id);
        if is_known {
            self.advance_fetch(id);
        } else {
            let reason = "the publisher has not answered in time";
            self.fail_fetch(id, RequestError::new(RequestErrorCode::TIMEOUT, reason));
        }
    }
}

/// An End of Range indicator stands for everything up to its location, which may be the last one
/// of a group.
fn pass_marker(cursor: &mut FetchCursor, end: AbsoluteLocation) {
    if cursor.is_ahead(end) {
        cursor.pass(end);
    }
}
