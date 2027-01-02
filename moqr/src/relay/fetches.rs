//! The FETCHes and fills that are going on: what each of them still needs, and what waits for its
//! subscriber.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

use moqp::code::ResetStreamErrorCode;
use moqp::filter::{LocationFilter, SubscribeRange, to_fetch_range};
use moqp::message::Fetch;
use moqp::object::{DataStreamId, TrackItem};
use moqp::parameter::{FetchParameters, GroupOrder};
use moqp::track::{AbsoluteLocation, FullTrackName};
use moqp::{MoQPublishError, RequestId};

use super::{RequestKey, SessionId, TrackId};
use crate::cache::{CacheStep, unknown_from};
use crate::item_queue::ItemQueue;
use crate::location_ranges::{END, FetchCursor, end_of_group, last_in, range};
use crate::{MoQCache, SubscriberId};

/// Cached payloads go out in pieces of this size, so that no stream takes too much at once.
const PIECE_BYTES: usize = 16 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FetchId(pub(super) u64);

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

/// Who gets the objects, if it is not a FETCH.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Fill {
    pub(super) track: TrackId,
    pub(super) subscriber: SubscriberId,
    /// The REQUEST_UPDATE that has asked for it.
    pub(super) update: Option<RequestId>,
}

/// Why nobody asks the publisher any more. The rest comes from the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GivenUp {
    Failed,
    TimedOut,
}

/// What comes next, when there is nothing to do for the publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Advance {
    /// Nothing now.
    Wait,
    /// There is more for the subscriber, and it goes on.
    Again,
    /// The subscription is about to bring the next object.
    Live,
    /// A publisher has to tell about these.
    Ask(SubscribeRange),
}

/// What an item of the publisher was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Written {
    /// Nobody has asked for it.
    Nothing,
    /// It waits for the answer of the publisher.
    Early,
    Queued,
    /// That was all of this part.
    End,
    Reset(ResetStreamErrorCode),
}

/// What to do when a publisher has failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterFailure {
    /// The subscriber has a part of an object, and the rest does not come.
    Reset,
    /// Another publisher may go on.
    GoOn,
}

/// What to do when the publishers have had their time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterTimeout {
    Nothing,
    /// First the object that has begun. It may be too large to come before the subscriber reads.
    FinishObject,
    /// The publisher of this request, if there is one, is not needed any more.
    Stop(Option<RequestKey>),
}

/// One FETCH of a subscriber, or one fill.
#[derive(Debug)]
pub(super) struct FetchState {
    id: FetchId,
    key: RequestKey,
    fill: Option<Fill>,
    name: FullTrackName,
    filter: LocationFilter,
    order: GroupOrder,
    /// What the subscriber does not have yet. `None`: only the publisher knows the end.
    cursor: Option<FetchCursor>,
    /// FETCH_OK is out. A fill needs none.
    is_answered: bool,
    has_begun: bool,
    is_blocked: bool,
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

/// All of them.
#[derive(Debug, Default)]
pub(super) struct Fetches {
    fetches: BTreeMap<FetchId, FetchState>,
    /// Those that wait for an object of a subscription.
    waiting_for_live: BTreeSet<FetchId>,
}

impl Fetches {
    pub(super) fn insert(&mut self, state: FetchState) {
        self.fetches.insert(state.id, state);
    }

    pub(super) fn remove(&mut self, id: FetchId) -> Option<FetchState> {
        self.waiting_for_live.remove(&id);
        self.fetches.remove(&id)
    }

    pub(super) fn get(&self, id: FetchId) -> Option<&FetchState> {
        self.fetches.get(&id)
    }

    pub(super) fn get_mut(&mut self, id: FetchId) -> Option<&mut FetchState> {
        self.fetches.get_mut(&id)
    }

    /// The fills of this subscriber.
    pub(super) fn fills_of(&self, track: TrackId, subscriber: SubscriberId) -> Vec<FetchId> {
        let is_one = |fill: Fill| fill.track == track && fill.subscriber == subscriber;
        let fills = self.fetches.values();
        let fills = fills.filter(|state| state.fill.is_some_and(is_one));
        fills.map(|state| state.id).collect()
    }

    /// All of this track.
    pub(super) fn of_track(&self, name: &FullTrackName) -> Vec<FetchId> {
        let fetches = self.fetches.values().filter(|state| state.name == *name);
        fetches.map(|state| state.id).collect()
    }

    pub(super) fn wait_for_live(&mut self, id: FetchId) {
        self.waiting_for_live.insert(id);
    }

    pub(super) fn stop_waiting(&mut self, id: FetchId) {
        self.waiting_for_live.remove(&id);
    }

    pub(super) fn is_any_waiting(&self) -> bool {
        !self.waiting_for_live.is_empty()
    }

    /// Those that wait for an object of this track. They wait no more.
    pub(super) fn take_waiting(&mut self, name: &FullTrackName) -> Vec<FetchId> {
        let Self {
            fetches,
            waiting_for_live,
        } = self;
        let is_one = |id: &FetchId| fetches.get(id).is_none_or(|state| state.name == *name);
        let waiting: Vec<_> = waiting_for_live.iter().copied().filter(is_one).collect();
        for id in &waiting {
            waiting_for_live.remove(id);
        }
        waiting
    }

    pub(super) fn buffered_bytes(&self) -> usize {
        self.fetches.values().map(FetchState::buffered_bytes).sum()
    }

    /// The same, from the items themselves.
    #[cfg(test)]
    pub(super) fn counted_bytes(&self) -> usize {
        self.fetches.values().map(FetchState::counted_bytes).sum()
    }

    /// For tests: what is left.
    #[cfg(test)]
    pub(super) fn leftovers(&self) -> [(&'static str, usize); 2] {
        [
            ("fetches", self.fetches.len()),
            ("waiting fetches", self.waiting_for_live.len()),
        ]
    }
}

impl FetchState {
    /// A FETCH. `selected`: what it asks for, if that is known already.
    pub(super) fn new(
        id: FetchId,
        key: RequestKey,
        name: FullTrackName,
        filter: LocationFilter,
        order: GroupOrder,
        selected: Option<SubscribeRange>,
    ) -> Self {
        Self {
            id,
            key,
            fill: None,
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
        }
    }

    /// For a subscription, which `key` is.
    pub(super) fn new_fill(
        id: FetchId,
        key: RequestKey,
        fill: Fill,
        name: FullTrackName,
        order: GroupOrder,
        selected: SubscribeRange,
    ) -> Self {
        let filter = LocationFilter::None;
        Self {
            fill: Some(fill),
            is_answered: true,
            ..Self::new(id, key, name, filter, order, Some(selected))
        }
    }

    pub(super) fn key(&self) -> RequestKey {
        self.key
    }

    pub(super) fn fill(&self) -> Option<Fill> {
        self.fill
    }

    pub(super) fn name(&self) -> &FullTrackName {
        &self.name
    }

    pub(super) fn is_answered(&self) -> bool {
        self.is_answered
    }

    /// Whether it is known what the subscriber gets.
    pub(super) fn is_range_known(&self) -> bool {
        self.cursor.is_some()
    }

    /// What waits for the subscriber, and for the answer of the publisher.
    pub(super) fn buffered_bytes(&self) -> usize {
        let early = self.upstream.as_ref().map(|upstream| &upstream.early);
        self.queue.bytes() + early.map_or(0, ItemQueue::bytes)
    }

    #[cfg(test)]
    fn counted_bytes(&self) -> usize {
        let early = self.upstream.as_ref().map(|upstream| &upstream.early);
        self.queue.counted_bytes() + early.map_or(0, ItemQueue::counted_bytes)
    }

    // --- To the subscriber

    /// FETCH_OK has to go out now, if it is not out yet and can be written. Returns its end.
    pub(super) fn accept(&mut self) -> Option<AbsoluteLocation> {
        let end = self.cursor.as_ref()?.range().end;
        if self.fill.is_some() || std::mem::replace(&mut self.is_answered, true) {
            return None;
        }
        Some(end)
    }

    pub(super) fn set_blocked(&mut self, is_blocked: bool) {
        self.is_blocked = is_blocked;
    }

    pub(super) fn can_be_read(&self) -> bool {
        self.is_answered && !self.is_blocked
    }

    /// The subscriber has read all that is there, and this was not the end.
    pub(super) fn is_out_of_items(&self) -> bool {
        self.queue.is_empty() && !self.is_done
    }

    pub(super) fn poll_item(&mut self) -> Option<TrackItem> {
        if self.queue.is_empty() || self.has_begun {
            return self.queue.pop();
        }
        self.has_begun = true;
        self.is_blocked = true;
        let data_stream_id = self.id.stream();
        Some(match self.fill {
            None => TrackItem::BeginFetch { data_stream_id },
            Some(fill) => TrackItem::BeginFill {
                data_stream_id,
                update: fill.update,
            },
        })
    }

    /// The stream ends here. Returns our request for the publisher, which nobody needs any more.
    pub(super) fn reset(&mut self, code: ResetStreamErrorCode) -> Option<RequestKey> {
        self.queue.take();
        self.queue.push(TrackItem::Reset {
            data_stream_id: self.id.stream(),
            code,
        });
        self.is_done = true;
        // Nothing holds up a reset, once the subscriber knows the stream.
        self.is_blocked = false;
        self.take_upstream()
    }

    /// Goes on with what the cache has, until it needs somebody else. One step at a time.
    pub(super) fn advance(
        &mut self,
        cache: Option<&mut MoQCache>,
        now: Instant,
        max_bytes: usize,
    ) -> Advance {
        if self.is_done || self.upstream.is_some() {
            return Advance::Wait;
        }
        // Without an answer, the subscriber does not read, and nothing would ever go on.
        if self.is_answered && self.queue.bytes() >= max_bytes / 2 {
            return Advance::Wait;
        }
        let Some(cursor) = &mut self.cursor else {
            return Advance::Wait;
        };
        let step = match cache {
            Some(cache) => cache.read(&self.name, cursor, now),
            None => cursor.next().map_or(CacheStep::End, |at| {
                CacheStep::Unknown(unknown_from(cursor, at, None, None))
            }),
        };
        let data_stream_id = self.id.stream();
        match step {
            CacheStep::Object(object) => {
                cursor.pass(AbsoluteLocation::new(object.header.group, object.header.id));
                self.queue.push(TrackItem::BeginObject {
                    data_stream_id,
                    header: object.header,
                    length: object.payload.len() as u64,
                    at: object.at,
                });
                let mut rest = object.payload;
                while !rest.is_empty() {
                    let payload = rest.split_to(rest.len().min(PIECE_BYTES));
                    self.queue.push(TrackItem::ObjectPayload {
                        data_stream_id,
                        payload,
                    });
                }
            }
            CacheStep::InProgress => match cursor.next() {
                Some(at) if self.given_up == Some(GivenUp::TimedOut) => {
                    self.give_up_range(range(at, at), GivenUp::TimedOut);
                }
                _ => return Advance::Live,
            },
            CacheStep::Unknown(part) => match self.given_up {
                Some(why) if self.is_answered || why == GivenUp::TimedOut => {
                    self.give_up_range(part, why);
                }
                _ => return Advance::Ask(part),
            },
            CacheStep::End => {
                self.queue.push(TrackItem::EndOfFetch { data_stream_id });
                self.is_done = true;
            }
        }
        Advance::Again
    }

    /// Nobody can tell about these.
    fn give_up_range(&mut self, part: SubscribeRange, why: GivenUp) {
        let data_stream_id = self.id.stream();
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

    // --- To the publisher

    /// Our FETCH for a part. `None`: for all that the subscriber wants, because nobody here knows
    /// how much that is.
    pub(super) fn request_for(&self, part: Option<SubscribeRange>) -> Fetch {
        Fetch::new(self.name.clone()).with_params(
            FetchParameters::default()
                .with_filter(match part {
                    None => self.filter,
                    Some(part) if part.end == END => LocationFilter::AbsoluteStart(part.start),
                    Some(part) if part.end.object == u64::MAX => {
                        LocationFilter::AbsoluteStartGroupEnd {
                            start: part.start,
                            end_group: part.end.group,
                        }
                    }
                    Some(part) => LocationFilter::AbsoluteRange {
                        start: part.start,
                        end: part.end,
                    },
                })
                .with_group_order(self.order),
        )
    }

    pub(super) fn set_upstream(&mut self, key: RequestKey, part: Option<SubscribeRange>) {
        self.upstream = Some(Upstream {
            key,
            cursor: part.map(|part| FetchCursor::new(part, self.order)),
            end: None,
            early: ItemQueue::default(),
            is_blocked: false,
            missing: 0,
            is_skipping: false,
        });
    }

    /// It has ended, or nobody needs it any more.
    pub(super) fn take_upstream(&mut self) -> Option<RequestKey> {
        self.upstream.take().map(|upstream| upstream.key)
    }

    pub(super) fn has_failed(&self, publisher: SessionId) -> bool {
        self.failed.contains(&publisher)
    }

    pub(super) fn add_failed(&mut self, publisher: SessionId) {
        self.failed.push(publisher);
    }

    /// Whether a publisher could be asked where the track is, to know the range.
    pub(super) fn needs_largest(&self) -> bool {
        matches!(
            self.filter,
            LocationFilter::RelativeStart(_) | LocationFilter::NextObject
        )
    }

    /// The Largest Object of the track is known now. `false`: nothing is selected.
    pub(super) fn select(&mut self, largest: Option<AbsoluteLocation>) -> bool {
        let selected = to_fetch_range(self.filter, largest);
        self.cursor = selected.map(|range| FetchCursor::new(range, self.order));
        self.cursor.is_some()
    }

    /// The FETCH_OK of the publisher. Returns what came before it, or `None` if it selects
    /// nothing.
    pub(super) fn on_ok(&mut self, end: AbsoluteLocation) -> Option<VecDeque<TrackItem>> {
        let is_known = self.cursor.is_some() || self.select(Some(end));
        let cursor = self.cursor;
        let upstream = self.upstream.as_mut()?;
        upstream.end = Some(end);
        if !is_known {
            return None;
        }
        // It was asked for all, if it was not asked for a part.
        upstream.cursor = upstream.cursor.or(cursor);
        Some(upstream.early.take())
    }

    /// The publisher cannot go on.
    pub(super) fn on_failure(&mut self) -> Option<AfterFailure> {
        let is_in_object = self.is_in_object();
        let upstream = self.upstream.take()?;
        self.failed.push(upstream.key.0);
        if is_in_object && self.is_answered {
            return Some(AfterFailure::Reset);
        }
        if is_in_object {
            // The subscriber has read nothing yet, so the next publisher can begin again.
            self.queue.take();
            let whole = self.cursor.map(|cursor| cursor.range());
            self.cursor = whole.map(|range| FetchCursor::new(range, self.order));
        }
        Some(AfterFailure::GoOn)
    }

    /// No publisher can tell more. `false`: the subscriber has nothing yet, so it can hear why.
    pub(super) fn give_up(&mut self) -> bool {
        let has_nothing = !self.has_begun && self.queue.is_empty();
        if !self.is_answered || (self.fill.is_some() && has_nothing) {
            return false;
        }
        self.given_up.get_or_insert(GivenUp::Failed);
        true
    }

    pub(super) fn set_timed_out(&mut self) {
        self.given_up = Some(GivenUp::TimedOut);
    }

    pub(super) fn is_timed_out(&self) -> bool {
        self.given_up == Some(GivenUp::TimedOut)
    }

    pub(super) fn on_timeout(&mut self) -> AfterTimeout {
        if self.is_done {
            return AfterTimeout::Nothing;
        }
        self.set_timed_out();
        if self.is_in_object() {
            return AfterTimeout::FinishObject;
        }
        AfterTimeout::Stop(self.take_upstream())
    }

    /// The publisher is late, and no object needs its end any more.
    pub(super) fn is_over(&self) -> bool {
        self.is_timed_out() && !self.is_in_object()
    }

    /// The subscriber reads more slowly than the publisher writes. Returns the request of ours
    /// that has to wait from now on.
    pub(super) fn hold(&mut self, max_bytes: usize) -> Option<RequestKey> {
        let is_full = self.buffered_bytes() >= max_bytes;
        let upstream = self.upstream.as_mut()?;
        let is_new = is_full && !std::mem::replace(&mut upstream.is_blocked, true);
        is_new.then_some(upstream.key)
    }

    /// There is room again. Returns the request of ours that goes on.
    pub(super) fn resume(&mut self, max_bytes: usize) -> Option<RequestKey> {
        let has_room = self.buffered_bytes() < max_bytes / 2;
        let upstream = self.upstream.as_mut()?;
        (has_room && std::mem::take(&mut upstream.is_blocked)).then_some(upstream.key)
    }

    // --- From the publisher

    /// One item for our request `key`. An error: the track is malformed.
    pub(super) fn write(
        &mut self,
        key: RequestKey,
        item: TrackItem,
        mut cache: Option<&mut MoQCache>,
        now: Instant,
    ) -> Result<Written, MoQPublishError> {
        let Some(upstream) = self.upstream.as_mut().filter(|it| it.key == key) else {
            return Ok(Written::Nothing);
        };
        let Some(part) = &mut upstream.cursor else {
            upstream.early.push(item);
            return Ok(Written::Early);
        };
        let stream = self.id.stream();
        match item {
            TrackItem::BeginObject {
                header, length, at, ..
            } => {
                let location = AbsoluteLocation::new(header.group, header.id);
                upstream.missing = length;
                upstream.is_skipping = !part.is_ahead(location);
                if upstream.is_skipping {
                    return Ok(Written::Nothing);
                }
                let gaps = part.gaps_before(Some(location));
                part.pass(location);
                if let Some(cursor) = &mut self.cursor {
                    cursor.pass(location);
                }
                let item = TrackItem::BeginObject {
                    data_stream_id: stream,
                    header,
                    length,
                    at,
                };
                if let Some(cache) = &mut cache {
                    for gap in gaps {
                        cache.found_missing(&self.name, gap);
                    }
                    cache.write_fetched(&self.name, self.id.0, &item, now)?;
                }
                self.queue.push(item);
            }
            TrackItem::ObjectPayload { payload, .. } => {
                upstream.missing = upstream.missing.saturating_sub(payload.len() as u64);
                if upstream.is_skipping {
                    return Ok(Written::Nothing);
                }
                let item = TrackItem::ObjectPayload {
                    data_stream_id: stream,
                    payload,
                };
                if let Some(cache) = &mut cache {
                    cache.write_fetched(&self.name, self.id.0, &item, now)?;
                }
                self.queue.push(item);
            }
            TrackItem::EndOfNonExistentRange { end, .. } => {
                if !part.is_ahead(end) && end != last_in(part.range(), part.order()) {
                    return Ok(Written::Nothing);
                }
                let mut gaps = part.gaps_before(Some(end));
                gaps.push(range(end, end));
                pass_marker(part, end);
                if let Some(cursor) = &mut self.cursor {
                    pass_marker(cursor, end);
                }
                if let Some(cache) = &mut cache {
                    for gap in gaps {
                        cache.found_missing(&self.name, gap);
                    }
                }
                self.queue.push(TrackItem::EndOfNonExistentRange {
                    data_stream_id: stream,
                    end,
                });
            }
            TrackItem::EndOfUnknownRange { end, .. }
            | TrackItem::EndOfTimedOutRange { end, .. } => {
                pass_marker(part, end);
                if let Some(cursor) = &mut self.cursor {
                    pass_marker(cursor, end);
                }
                self.queue.push(match item {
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
                if let (Some(cache), Some(end)) = (&mut cache, upstream.end) {
                    for gap in gaps.into_iter().filter(|gap| gap.start <= end) {
                        cache.found_missing(&self.name, range(gap.start, gap.end.min(end)));
                    }
                }
                if let (Some(cursor), Some(rest)) = (&mut self.cursor, rest_of(part)) {
                    cursor.pass_range(rest);
                }
                return Ok(Written::End);
            }
            TrackItem::Reset { code, .. } => return Ok(Written::Reset(code)),
            _ => return Ok(Written::Nothing),
        }
        Ok(Written::Queued)
    }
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

/// An End of Range indicator stands for everything up to its location, which may be the last one
/// of a group.
fn pass_marker(cursor: &mut FetchCursor, end: AbsoluteLocation) {
    if cursor.is_ahead(end) {
        cursor.pass(end);
    }
}
