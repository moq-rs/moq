use std::time::Instant;

use bytes::Bytes;
use moqp::code::ResetStreamErrorCode;
use moqp::filter::LocationFilter;
use moqp::object::{ObjectHeader, TrackItem};
use moqp::parameter::GroupOrder;

use super::{S, at, key, name};
use crate::location_ranges::range;
use crate::relay::fetches::{Advance, AfterFailure, FetchId, FetchState, Fetches, Written};

const ID: FetchId = FetchId(1);
const MAX_BYTES: usize = 1000;

/// A FETCH for the first two objects, without a cache, and its answer.
fn fetch() -> FetchState {
    let order = GroupOrder::OldestFirst;
    let selected = Some(range(at(0, 0), at(0, 1)));
    let filter = LocationFilter::None;
    let mut state = FetchState::new(ID, key(1, 0), name("a"), filter, order, selected);
    let first = state.advance(None, Instant::now(), MAX_BYTES);
    assert_eq!(first, Advance::Ask(range(at(0, 0), at(0, 1))));
    assert_eq!(state.accept(), Some(at(0, 1)));
    state
}

/// The same, and a publisher is asked.
fn asked() -> FetchState {
    let mut state = fetch();
    state.set_upstream(key(2, 1), Some(range(at(0, 0), at(0, 1))));
    let next = state.advance(None, Instant::now(), MAX_BYTES);
    assert_eq!(next, Advance::Wait);
    state
}

fn write(state: &mut FetchState, item: TrackItem) -> Written {
    state.write(key(2, 1), item, None, Instant::now()).unwrap()
}

fn begin(object: u64, length: u64) -> TrackItem {
    TrackItem::BeginObject {
        data_stream_id: S,
        header: ObjectHeader::new(0, object),
        length,
        at: Instant::now(),
    }
}

fn payload(length: usize) -> TrackItem {
    TrackItem::ObjectPayload {
        data_stream_id: S,
        payload: Bytes::from(vec![0; length]),
    }
}

/// Everything for the subscriber, in short.
fn read(state: &mut FetchState) -> Vec<&'static str> {
    let items = std::iter::from_fn(|| state.poll_item());
    let items = items.map(|item| match item {
        TrackItem::BeginFetch { .. } => "begin",
        TrackItem::BeginObject { .. } => "object",
        TrackItem::ObjectPayload { .. } => "payload",
        TrackItem::EndOfUnknownRange { .. } => "unknown",
        TrackItem::EndOfFetch { .. } => "end",
        TrackItem::Reset { .. } => "reset",
        other => panic!("{other:?}"),
    });
    items.collect()
}

/// A fill and the subgroups of its subscription share a request, but never a stream.
#[test]
fn a_stream_tells_its_fetch() {
    let mut state = asked();
    write(&mut state, begin(0, 0));
    let begin = state.poll_item().unwrap();
    let stream = begin.data_stream_id().unwrap();
    assert_eq!(FetchId::of_stream(stream), Some(ID));
    assert_eq!(FetchId::of_stream(S), None);
}

/// Its answer goes out once.
#[test]
fn a_fetch_has_one_answer() {
    let mut state = fetch();
    assert!(state.is_answered());
    assert_eq!(state.accept(), None);
}

/// The next publisher is asked for the rest.
#[test]
fn a_publisher_may_fail_between_objects() {
    let mut state = asked();
    assert_eq!(write(&mut state, begin(0, 1)), Written::Queued);
    assert_eq!(write(&mut state, payload(1)), Written::Queued);
    assert_eq!(state.on_failure(), Some(AfterFailure::GoOn));
    assert!(state.has_failed(key(2, 1).0));
    let rest = range(at(0, 1), at(0, 1));
    assert_eq!(
        state.advance(None, Instant::now(), MAX_BYTES),
        Advance::Ask(rest)
    );
    // Nobody can tell more.
    assert!(state.give_up());
    while state.advance(None, Instant::now(), MAX_BYTES) == Advance::Again {}
    let items = read(&mut state);
    assert_eq!(items, ["begin", "object", "payload", "unknown", "end"]);
}

/// A part of an object cannot be taken back.
#[test]
fn a_publisher_may_fail_within_an_object() {
    let mut state = asked();
    write(&mut state, begin(0, 2));
    write(&mut state, payload(1));
    assert_eq!(state.on_failure(), Some(AfterFailure::Reset));
    assert_eq!(state.reset(ResetStreamErrorCode::INTERNAL_ERROR), None);
    assert_eq!(read(&mut state), ["begin", "reset"]);
}

/// The publisher waits while there is too much, and goes on when half of it is gone.
#[test]
fn a_slow_subscriber_holds_the_publisher() {
    let mut state = asked();
    assert_eq!(state.hold(MAX_BYTES), None);
    write(&mut state, begin(0, 2000));
    write(&mut state, payload(1000));
    assert_eq!(state.hold(MAX_BYTES), Some(key(2, 1)));
    assert_eq!(state.hold(MAX_BYTES), None);
    assert_eq!(state.resume(MAX_BYTES), None);
    read(&mut state);
    assert_eq!(state.buffered_bytes(), 0);
    assert_eq!(state.resume(MAX_BYTES), Some(key(2, 1)));
    assert_eq!(state.resume(MAX_BYTES), None);
}

#[test]
fn a_fetch_waits_for_objects_of_its_own_track() {
    let mut fetches = Fetches::default();
    fetches.insert(fetch());
    fetches.wait_for_live(ID);
    assert_eq!(fetches.take_waiting(&name("b")), []);
    assert_eq!(fetches.take_waiting(&name("a")), [ID]);
    assert!(!fetches.is_any_waiting());
    fetches.wait_for_live(ID);
    assert!(fetches.remove(ID).is_some());
    assert!(fetches.leftovers().iter().all(|(_, left)| *left == 0));
}
