//! The cache: what it knows, what it forgets, and what it takes for malformed. Many scenarios are
//! those of moxygen's `MoQCacheTests`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqp::code::{PublishDoneStatusCode, ResetStreamErrorCode};
use moqp::filter::SubscribeRange;
use moqp::message::PublishDone;
use moqp::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, ObjectStatus, SubgroupIdFormat, TrackItem,
};
use moqp::parameter::GroupOrder;
use moqp::property::{PropertyValue, encode_properties};
use moqp::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqp::{MoQPublishError, property};
use rstest::rstest;

use super::Random;
use super::allocator::Meter;
use crate::cache::{CacheStep, Verdict};
use crate::location_ranges::{END, FetchCursor, end_of_group, range};
use crate::{CacheSettings, MoQCache};

const A: DataStreamId = DataStreamId::new(1);
const B: DataStreamId = DataStreamId::new(2);
const ASCENDING: GroupOrder = GroupOrder::OldestFirst;
const DESCENDING: GroupOrder = GroupOrder::NewestFirst;

type Written = Result<Verdict, MoQPublishError>;

fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

fn name(track: &str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["n"]), track.to_owned())
}

fn header(group: u64, id: u64) -> ObjectHeader {
    ObjectHeader::new(group, id).with_subgroup(0)
}

fn with_status(mut header: ObjectHeader, status: ObjectStatus) -> ObjectHeader {
    header.status = status;
    header
}

/// The same one, which would be fine if it were alone.
fn with_two_gaps(mut header: ObjectHeader, nests: bool) -> ObjectHeader {
    let gap = (property::PRIOR_OBJECT_ID_GAP, PropertyValue::Integer(1));
    let mut second = gap.clone();
    if nests {
        let nested = encode_properties([gap.clone()]).unwrap();
        let nested = PropertyValue::Bytes(nested);
        second = (property::IMMUTABLE_PROPERTIES, nested);
    }
    header.extensions = encode_properties([gap, second]).unwrap();
    header
}

fn with_gap(mut header: ObjectHeader, property: u64, gap: u64) -> ObjectHeader {
    header.extensions = encode_properties([(property, PropertyValue::Integer(gap))]).unwrap();
    header
}

fn begin_object(
    stream: DataStreamId,
    header: &ObjectHeader,
    length: usize,
    at: Instant,
) -> TrackItem {
    TrackItem::BeginObject {
        data_stream_id: stream,
        header: header.clone(),
        length: length as u64,
        at,
    }
}

fn payload(stream: DataStreamId, payload: &str) -> TrackItem {
    TrackItem::ObjectPayload {
        data_stream_id: stream,
        payload: Bytes::copy_from_slice(payload.as_bytes()),
    }
}

struct Test {
    cache: MoQCache,
    name: FullTrackName,
    now: Instant,
}

impl Test {
    fn new() -> Self {
        Self::with(CacheSettings::default())
    }

    fn with(settings: CacheSettings) -> Self {
        Self {
            cache: MoQCache::new(settings),
            name: name("t"),
            now: Instant::now(),
        }
    }

    fn write(&mut self, item: TrackItem) -> Written {
        self.cache.write_live(&self.name, &item, self.now)
    }

    fn begin(&mut self, stream: DataStreamId, group: u64, contains_last_in_group: bool) {
        let options =
            BeginSubgroupOptions::default().with_contains_last_in_group(contains_last_in_group);
        self.write(TrackItem::BeginSubgroup {
            data_stream_id: stream,
            group,
            subgroup: SubgroupIdFormat::Zero,
            priority: None,
            options,
        })
        .unwrap();
    }

    fn object(&mut self, stream: DataStreamId, header: &ObjectHeader, text: &str) -> Written {
        let verdict = self.write(begin_object(stream, header, text.len(), self.now))?;
        if !text.is_empty() && verdict == Verdict::Forward {
            self.write(payload(stream, text))?;
        }
        Ok(verdict)
    }

    fn end(&mut self, stream: DataStreamId) -> Written {
        self.write(TrackItem::EndOfSubgroup {
            data_stream_id: stream,
        })
    }

    /// A whole group on one stream.
    fn group(&mut self, group: u64, ids: impl IntoIterator<Item = u64>) {
        self.begin(A, group, true);
        for id in ids {
            self.object(A, &header(group, id), "x").unwrap();
        }
        self.end(A).unwrap();
    }

    fn fetched(&mut self, header: &ObjectHeader, text: &str) -> Result<(), MoQPublishError> {
        let item = begin_object(A, header, text.len(), self.now);
        self.cache.write_fetched(&self.name, 7, &item, self.now)?;
        if text.is_empty() {
            return Ok(());
        }
        self.cache
            .write_fetched(&self.name, 7, &payload(A, text), self.now)
    }

    fn has(&self, group: u64, id: u64) -> bool {
        self.cache
            .get(&self.name, at(group, id), self.now)
            .is_some()
    }

    /// The steps of a FETCH, if nobody knows more than the cache.
    fn read(&mut self, range: SubscribeRange, order: GroupOrder) -> Vec<String> {
        let mut cursor = FetchCursor::new(range, order);
        let mut steps = Vec::new();
        loop {
            match self.cache.read(&self.name, &mut cursor, self.now) {
                CacheStep::Object(object) => {
                    let location = at(object.header.group, object.header.id);
                    steps.push(show(location));
                    cursor.pass(location);
                }
                CacheStep::InProgress => {
                    steps.push("coming".to_owned());
                    cursor.pass(cursor.next().unwrap());
                }
                CacheStep::Unknown(range) => {
                    steps.push(format!("?{}-{}", show(range.start), show(range.end)));
                    cursor.pass_range(range);
                }
                CacheStep::End => return steps,
            }
            assert!(steps.len() < 1000);
        }
    }
}

fn show(location: AbsoluteLocation) -> String {
    match location.object {
        u64::MAX => format!("{}.end", location.group),
        id => format!("{}.{id}", location.group),
    }
}

#[test]
fn a_live_track_can_be_fetched() {
    let mut test = Test::new();
    test.group(0, [0, 1, 2]);
    test.group(1, [0, 1]);
    let all = range(at(0, 0), at(1, 1));
    assert_eq!(
        test.read(all, ASCENDING),
        ["0.0", "0.1", "0.2", "1.0", "1.1"]
    );
    assert_eq!(
        test.read(all, DESCENDING),
        ["1.0", "1.1", "0.0", "0.1", "0.2"]
    );
    assert_eq!(test.cache.largest(&test.name), Some(at(1, 1)));
}

/// The numbers of the objects have a gap, but nobody has said that nothing is there.
#[test]
fn what_nobody_has_said_is_unknown() {
    let mut test = Test::new();
    test.begin(A, 1, false);
    test.object(A, &header(1, 1), "x").unwrap();
    test.object(A, &header(1, 4), "x").unwrap();
    test.end(A).unwrap();
    assert_eq!(
        test.read(range(at(0, 0), at(3, 5)), ASCENDING),
        ["?0.0-1.0", "1.1", "?1.2-1.3", "1.4", "?1.5-3.5"]
    );
    assert_eq!(
        test.read(range(at(0, 0), at(3, 5)), DESCENDING),
        [
            "?2.0-3.5",
            "?1.0-1.0",
            "1.1",
            "?1.2-1.3",
            "1.4",
            "?1.5-1.end",
            "?0.0-0.end"
        ]
    );
    assert_eq!(
        test.read(range(at(0, 3), at(1, 1)), DESCENDING),
        ["?1.0-1.0", "1.1", "?0.3-0.end"]
    );
}

#[test]
fn a_track_that_nobody_knows_is_unknown() {
    let mut test = Test::new();
    let all = range(at(2, 3), at(7, 1));
    for order in [ASCENDING, DESCENDING] {
        assert_eq!(test.read(all, order), ["?2.3-7.1"]);
    }
    assert_eq!(test.cache.num_cached_tracks(), 0);
}

#[rstest]
#[case::end_of_group(with_status(header(1, 2), ObjectStatus::EndOfGroup), &["1.0", "1.1"], "?2.0-2.9")]
#[case::end_of_track(with_status(header(1, 2), ObjectStatus::EndOfTrack), &["1.0", "1.1"], "")]
#[case::object_gap(with_gap(header(1, 5), property::PRIOR_OBJECT_ID_GAP, 3), &["1.0", "1.1", "1.5"], "?1.6-2.9")]
fn the_publisher_says_what_is_missing(
    #[case] last: ObjectHeader,
    #[case] known: &[&str],
    #[case] unknown: &str,
) {
    let mut test = Test::new();
    test.begin(A, 1, false);
    test.object(A, &header(1, 0), "x").unwrap();
    test.object(A, &header(1, 1), "x").unwrap();
    test.object(A, &last, "").unwrap();
    let mut expected = known.to_vec();
    expected.extend((!unknown.is_empty()).then_some(unknown));
    assert_eq!(test.read(range(at(1, 0), at(2, 9)), ASCENDING), expected);
    let is_end = last.status == ObjectStatus::EndOfTrack;
    assert_eq!(test.cache.is_end_of_track(&test.name, at(1, 1)), is_end);
}

#[test]
fn a_gap_may_cover_many_groups() {
    let mut test = Test::new();
    let now = 1 << 50;
    test.begin(A, now, true);
    let first = with_gap(header(now, 0), property::PRIOR_GROUP_ID_GAP, now - 3);
    test.object(A, &first, "x").unwrap();
    test.end(A).unwrap();
    let all = range(at(0, 0), at(now, 0));
    let newest = format!("{now}.0");
    assert_eq!(test.read(all, ASCENDING), ["?0.0-2.end", &newest]);
    assert_eq!(test.read(all, DESCENDING), [&newest, "?0.0-2.end"]);
}

/// As long as it comes, nobody has to ask for it. If it does not come after all, it is unknown.
#[test]
fn an_object_that_is_coming_is_not_unknown() {
    let mut test = Test::new();
    test.begin(A, 0, false);
    test.object(A, &header(0, 0), "x").unwrap();
    test.write(begin_object(A, &header(0, 1), 4, test.now))
        .unwrap();
    test.write(payload(A, "ab")).unwrap();
    let all = range(at(0, 0), at(0, 1));
    assert_eq!(test.read(all, ASCENDING), ["0.0", "coming"]);
    test.write(payload(A, "cd")).unwrap();
    assert_eq!(test.read(all, ASCENDING), ["0.0", "0.1"]);
    let object = test.cache.get(&test.name, at(0, 1), test.now);
    assert_eq!(object.unwrap().payload, "abcd");

    test.write(begin_object(A, &header(0, 2), 4, test.now))
        .unwrap();
    test.write(TrackItem::Reset {
        data_stream_id: A,
        code: ResetStreamErrorCode::CANCELLED,
    })
    .unwrap();
    assert_eq!(
        test.read(range(at(0, 2), at(0, 2)), ASCENDING),
        ["?0.2-0.2"]
    );
    // The same if the whole subscription ends.
    test.begin(A, 1, false);
    test.write(begin_object(A, &header(1, 0), 4, test.now))
        .unwrap();
    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
    test.write(TrackItem::PublishDone(done)).unwrap();
    assert_eq!(
        test.read(range(at(1, 0), at(1, 0)), ASCENDING),
        ["?1.0-1.0"]
    );
}

#[test]
fn a_fetch_fills_the_cache() {
    let mut test = Test::new();
    test.fetched(&header(0, 1), "x").unwrap();
    test.fetched(&header(0, 3), "").unwrap();
    test.cache
        .found_missing(&test.name, range(at(0, 0), at(1, 1)));
    let all = range(at(0, 0), at(1, 2));
    assert_eq!(test.read(all, ASCENDING), ["0.1", "0.3", "?1.2-1.2"]);
    assert_eq!(test.read(all, DESCENDING), ["?1.2-1.2", "0.1", "0.3"]);
}

/// 2.1.2: it was found missing, and then it comes. That is no mistake, but it stays missing.
#[test]
fn an_object_that_does_not_exist_is_skipped() {
    let mut test = Test::new();
    test.cache
        .found_missing(&test.name, range(at(0, 0), at(0, 4)));
    test.begin(A, 0, false);
    assert_eq!(test.object(A, &header(0, 3), "x"), Ok(Verdict::Skip));
    assert_eq!(test.object(A, &header(0, 5), "x"), Ok(Verdict::Forward));
    let all = range(at(0, 0), at(0, 5));
    assert_eq!(test.read(all, ASCENDING), ["0.5"]);
}

fn is_malformed(result: Result<Verdict, MoQPublishError>) -> bool {
    matches!(result, Err(MoQPublishError::MalformedTrack(_)))
}

/// 12.1, after a group with the objects 0 to 2, with its end, and the first two of the next.
#[rstest]
#[case::other_payload(header(1, 0), "y", true)]
#[case::same_payload(header(1, 0), "x", false)]
#[case::other_subgroup({ let mut h = header(1, 0); h.subgroup = Some(1); h }, "x", true)]
#[case::as_datagram({ let mut h = header(1, 0); h.subgroup = None; h }, "x", true)]
#[case::other_priority({ let mut h = header(1, 7); h.priority = Some(1); h }, "x", true)]
#[case::the_default_priority({ let mut h = header(1, 7); h.priority = Some(128); h }, "x", false)]
#[case::behind_the_end(header(0, 3), "x", true)]
#[case::end_before_an_object(with_status(header(1, 1), ObjectStatus::EndOfGroup), "", true)]
#[case::end_of_track_too_early(with_status(header(1, 1), ObjectStatus::EndOfTrack), "", true)]
#[case::gap_over_an_object(with_gap(header(1, 3), property::PRIOR_OBJECT_ID_GAP, 2), "x", true)]
#[case::gap(with_gap(header(1, 3), property::PRIOR_OBJECT_ID_GAP, 1), "x", false)]
#[case::gap_too_large(with_gap(header(1, 3), property::PRIOR_OBJECT_ID_GAP, 4), "x", true)]
#[case::gap_over_a_group(with_gap(header(2, 0), property::PRIOR_GROUP_ID_GAP, 1), "x", true)]
#[case::group_gap_too_large(with_gap(header(2, 0), property::PRIOR_GROUP_ID_GAP, 3), "x", true)]
#[case::two_gaps(with_two_gaps(header(1, 3), false), "x", true)]
#[case::two_gaps_one_of_them_nested(with_two_gaps(header(1, 3), true), "x", true)]
fn a_malformed_track_is_noticed(
    #[case] object: ObjectHeader,
    #[case] text: &str,
    #[case] expected: bool,
) {
    let mut test = Test::new();
    test.group(0, [0, 1, 2]);
    test.begin(B, 1, false);
    test.object(B, &header(1, 0), "x").unwrap();
    test.object(B, &header(1, 1), "x").unwrap();
    test.begin(A, object.group, false);
    let result = if object.subgroup.is_none() {
        test.write(TrackItem::Datagram {
            header: object,
            payload: Bytes::copy_from_slice(text.as_bytes()),
            last_in_group: false,
            at: test.now,
        })
    } else {
        test.object(A, &object, text)
    };
    assert_eq!(is_malformed(result), expected);
}

#[test]
fn a_subgroup_has_one_end() {
    let mut test = Test::new();
    test.begin(A, 0, false);
    test.object(A, &header(0, 0), "x").unwrap();
    test.object(A, &header(0, 5), "x").unwrap();
    test.begin(B, 0, false);
    test.object(B, &header(0, 3), "x").unwrap();
    assert!(is_malformed(test.end(B)));

    let mut test = Test::new();
    test.group(0, [0, 1]);
    test.begin(A, 0, false);
    test.object(A, &header(0, 1), "x").unwrap();
    test.end(A).unwrap();
    test.begin(A, 0, false);
    assert!(is_malformed(test.object(A, &header(0, 2), "x")));

    let mut test = Test::new();
    test.begin(A, 3, false);
    let first = with_gap(header(3, 0), property::PRIOR_GROUP_ID_GAP, 1);
    test.object(A, &first, "x").unwrap();
    let second = with_gap(header(3, 1), property::PRIOR_GROUP_ID_GAP, 2);
    assert!(is_malformed(test.object(A, &second, "x")));
}

#[test]
fn a_fetch_finds_a_malformed_track_too() {
    let mut test = Test::new();
    test.group(0, [0]);
    assert!(test.fetched(&header(0, 0), "x").is_ok());
    assert!(test.fetched(&header(0, 0), "y").is_err());
    assert!(test.fetched(&header(0, 1), "y").is_err());
}

#[test]
fn objects_expire() {
    let mut test = Test::new();
    let max = PropertyValue::Integer(100);
    let extensions = encode_properties([(property::MAX_CACHE_DURATION, max)]).unwrap();
    test.cache.set_extensions(&test.name, &extensions);
    assert_eq!(test.cache.extensions(&test.name), extensions);
    test.begin(A, 0, false);
    test.object(A, &header(0, 0), "x").unwrap();
    test.now += Duration::from_millis(60);
    test.object(A, &header(0, 1), "x").unwrap();
    let all = range(at(0, 0), at(0, 1));
    assert_eq!(test.read(all, ASCENDING), ["0.0", "0.1"]);
    test.now += Duration::from_millis(40);
    assert!(!test.has(0, 0) && test.has(0, 1));
    assert_eq!(test.read(all, ASCENDING), ["?0.0-0.0", "0.1"]);
    test.now += Duration::from_millis(60);
    assert_eq!(test.read(all, ASCENDING), ["?0.0-0.1"]);
    // What does not exist stays so.
    test.end(A).unwrap();
    test.group(1, [0]);
    test.now += Duration::from_millis(100);
    assert_eq!(
        test.read(range(at(1, 0), at(1, 5)), ASCENDING),
        ["?1.0-1.0"]
    );
}

#[test]
fn a_track_may_forbid_the_cache() {
    let mut test = Test::new();
    let none = PropertyValue::Integer(0);
    let extensions = encode_properties([(property::MAX_CACHE_DURATION, none)]).unwrap();
    test.cache.set_extensions(&test.name, &extensions);
    test.group(0, [0, 1]);
    assert_eq!(test.cache.cached_bytes(), 0);
    assert_eq!(
        test.read(range(at(0, 0), at(0, 9)), ASCENDING),
        ["?0.0-0.1"]
    );
}

#[test]
fn the_group_that_was_not_used_goes_first() {
    let settings = CacheSettings {
        max_cached_groups_per_track: 3,
        ..CacheSettings::default()
    };
    let mut test = Test::with(settings);
    for group in 0..3 {
        test.group(group, [0]);
    }
    test.read(range(at(0, 0), at(0, 0)), ASCENDING);
    test.group(3, [0]);
    let there: Vec<_> = (0..4).filter(|group| test.has(*group, 0)).collect();
    assert_eq!(there, [0, 2, 3]);
}

#[test]
fn the_track_that_was_not_used_goes_first() {
    let settings = CacheSettings {
        max_cached_tracks: 2,
        ..CacheSettings::default()
    };
    let mut test = Test::with(settings);
    for track in ["a", "b", "a", "c"] {
        test.name = name(track);
        test.group(0, [0]);
    }
    assert_eq!(test.cache.num_cached_tracks(), 2);
    for (track, is_there) in [("a", true), ("b", false), ("c", true)] {
        test.name = name(track);
        assert_eq!(test.has(0, 0), is_there, "{track}");
    }
    test.cache.remove_track(&name("a"));
    test.cache.remove_track(&name("c"));
    assert_eq!(test.cache.cached_bytes(), 0);
}

#[test]
fn it_keeps_to_its_bytes() {
    let settings = CacheSettings {
        max_cached_bytes: 10_000,
        max_cached_groups_per_track: 100,
        ..CacheSettings::default()
    };
    let mut test = Test::with(settings);
    let text = "x".repeat(1000);
    for group in 0..20 {
        test.begin(A, group, false);
        test.object(A, &header(group, 0), &text).unwrap();
        assert!(test.cache.cached_bytes() <= 10_000);
    }
    assert!(!test.has(12, 0) && test.has(13, 0));
    // Too large to stay, so nobody waits for it either.
    test.begin(A, 30, false);
    test.write(begin_object(A, &header(30, 0), 6000, test.now))
        .unwrap();
    let one = range(at(30, 0), at(30, 0));
    assert_eq!(test.read(one, ASCENDING), ["?30.0-30.0"]);
    // Many that are not complete.
    for stream in 10..30 {
        let stream = DataStreamId::new(stream);
        test.begin(stream, 40, false);
        let header = header(40, stream.0);
        test.write(begin_object(stream, &header, 2000, test.now))
            .unwrap();
        test.write(payload(stream, &text)).unwrap();
        assert!(test.cache.cached_bytes() <= 10_000);
    }
}

/// An object costs something before its first byte, and its properties may be longer than it is.
#[rstest]
#[case::short(0)]
#[case::with_long_properties(300)]
fn objects_that_have_only_begun_count(#[case] extra: usize) {
    let settings = CacheSettings {
        max_cached_bytes: 1024,
        max_cached_groups_per_track: 100,
        ..CacheSettings::default()
    };
    let mut test = Test::with(settings);
    for n in 1..=6 {
        let stream = DataStreamId::new(n);
        test.begin(stream, n, false);
        let mut header = header(n, 0);
        let value = PropertyValue::Bytes(vec![1; extra].into());
        header.extensions = encode_properties([(0x4001, value)]).unwrap();
        test.write(begin_object(stream, &header, 32, test.now))
            .unwrap();
        assert!(test.cache.cached_bytes() <= 1024);
        // Whoever has no room is not coming, so no FETCH may wait for it.
        let in_cache = n <= if extra == 0 { 3 } else { 1 };
        let one = range(at(n, 0), at(n, 0));
        let expected = if in_cache {
            "coming"
        } else {
            &format!("?{n}.0-{n}.0")
        };
        assert_eq!(test.read(one, ASCENDING), [expected]);
    }
    for n in 1..=6 {
        test.write(payload(DataStreamId::new(n), &"x".repeat(32)))
            .unwrap();
        assert!(test.cache.cached_bytes() <= 1024);
    }
    assert!(test.has(1, 0) && !test.has(6, 0));
}

/// What a publisher only promises does not push out what is there.
#[test]
fn a_promise_takes_no_room() {
    let settings = CacheSettings {
        max_cached_bytes: 10_000,
        ..CacheSettings::default()
    };
    let mut test = Test::with(settings);
    test.begin(A, 0, false);
    test.object(A, &header(0, 0), &"x".repeat(4000)).unwrap();
    test.begin(B, 1, false);
    test.write(begin_object(B, &header(1, 0), 5000, test.now))
        .unwrap();
    assert!(test.has(0, 0));
}

/// A publisher decides in which pieces an object comes. However small they are, the limit has to
/// mean something.
#[rstest]
fn pieces_of_an_object_take_little_more_than_its_payload(#[values(1, 10, 100, 1200)] piece: usize) {
    const LENGTH: usize = 1 << 20;
    let mut test = Test::new();
    test.begin(A, 0, false);
    test.write(begin_object(A, &header(0, 0), LENGTH, test.now))
        .unwrap();
    let meter = Meter::new();
    let text = "x".repeat(piece);
    for _ in 1..LENGTH.div_ceil(piece) {
        test.write(payload(A, &text)).unwrap();
    }
    let (live, peak) = (meter.live(), meter.peak());
    assert!(live <= 2 * LENGTH + 2000, "{live} bytes");
    assert!(peak <= 3 * LENGTH + 2000, "{peak} bytes");
    // Nothing is left over in the end. The rest is for the group.
    let rest = LENGTH - piece * (LENGTH.div_ceil(piece) - 1);
    test.write(payload(A, &"x".repeat(rest))).unwrap();
    assert!(test.has(0, 0));
    assert!(meter.live() <= LENGTH + 5000, "{} bytes", meter.live());
}

/// Even one object is too much.
#[test]
fn a_cache_may_be_too_small_for_anything() {
    let settings = CacheSettings {
        max_cached_bytes: 255,
        ..CacheSettings::default()
    };
    let mut test = Test::with(settings);
    test.begin(A, 0, false);
    for (id, text) in ["", "x", "y"].into_iter().enumerate() {
        test.object(A, &header(0, id as u64), text).unwrap();
        assert_eq!(test.cache.cached_bytes(), 0);
    }
    let datagram = TrackItem::Datagram {
        header: header(1, 0),
        payload: Bytes::from_static(b"x"),
        last_in_group: true,
        at: test.now,
    };
    test.write(datagram).unwrap();
    assert_eq!(test.cache.cached_bytes(), 0);
    assert_eq!(
        test.read(range(at(0, 0), at(0, 2)), ASCENDING),
        ["?0.0-0.2"]
    );
}

/// The whole track, what the subscription brings of it, and a small cache: every FETCH that asks
/// the publisher for what is unknown gets exactly what there is.
#[test]
fn a_fetch_gets_what_there_is() {
    for seed in 1..=2000 {
        let mut random = Random(seed);
        let settings = CacheSettings {
            max_cached_groups_per_track: 1 + random.below(4) as usize,
            max_cached_bytes: 1000 + random.below(4000) as usize,
            ..CacheSettings::default()
        };
        let mut test = Test::with(settings);
        // Some groups are missing, and some objects.
        let mut track = BTreeMap::new();
        for group in 0..6 {
            if !random.is_one_in(4) {
                let ids = (0..6).filter(|_| !random.is_one_in(3)).collect::<Vec<_>>();
                track.insert(group, ids);
            }
        }
        for _ in 0..12 {
            if random.is_one_in(2) {
                let group = random.below(6);
                let Some(ids) = track.get(&group).filter(|ids| !ids.is_empty()) else {
                    continue;
                };
                let is_complete = random.is_one_in(2);
                test.begin(A, group, is_complete);
                let from = random.below(ids.len() as u64) as usize;
                for id in &ids[from..] {
                    test.object(A, &header(group, *id), &format!("{group}.{id}"))
                        .unwrap();
                }
                if is_complete {
                    test.end(A).unwrap();
                }
                continue;
            }
            let ends = [random.below(48), random.below(48)];
            let [start, end] = [ends[0].min(ends[1]), ends[0].max(ends[1])];
            let place = |n: u64| match n % 8 {
                7 => end_of_group(n / 8),
                id => at(n / 8, id),
            };
            let all = range(place(start), place(end));
            let order = [ASCENDING, DESCENDING][random.below(2) as usize];
            let mut expected: Vec<_> = track
                .iter()
                .flat_map(|(group, ids)| ids.iter().map(|id| at(*group, *id)))
                .filter(|location| all.contains(*location))
                .collect();
            if order == DESCENDING {
                expected.sort_by_key(|at| (std::cmp::Reverse(at.group), at.object));
            }
            let mut got = Vec::new();
            let mut cursor = FetchCursor::new(all, order);
            for step in 0.. {
                assert!(step < 200, "{seed}: it does not end");
                match test.cache.read(&test.name, &mut cursor, test.now) {
                    CacheStep::Object(object) => {
                        let location = at(object.header.group, object.header.id);
                        assert_eq!(object.payload, show(location));
                        assert!(cursor.is_ahead(location));
                        got.push(location);
                        cursor.pass(location);
                    }
                    CacheStep::Unknown(part) => {
                        assert!(part.start <= part.end && part.end <= all.end);
                        assert!(part.start >= all.start);
                        let found = expected.iter().filter(|at| part.contains(**at));
                        let mut response = FetchCursor::new(part, order);
                        for location in found.copied().collect::<Vec<_>>() {
                            for gap in response.gaps_before(Some(location)) {
                                test.cache.found_missing(&test.name, gap);
                            }
                            let header = header(location.group, location.object);
                            test.fetched(&header, &show(location)).unwrap();
                            got.push(location);
                            response.pass(location);
                        }
                        for gap in response.gaps_before(None) {
                            test.cache.found_missing(&test.name, gap);
                        }
                        cursor.pass_range(part);
                    }
                    CacheStep::InProgress => panic!("nothing is coming"),
                    CacheStep::End => break,
                }
                assert!(test.cache.cached_bytes() <= settings.max_cached_bytes);
            }
            assert_eq!(got, expected, "{seed}: {all:?} {order:?}");
        }
        test.cache.remove_track(&name("t"));
        assert_eq!(test.cache.cached_bytes(), 0);
    }
    assert_eq!(END, end_of_group(u64::MAX));
}
