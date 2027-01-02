//! What a session keeps in memory, as the allocator counts it. The transport of these tests hands
//! over slices of large buffers, as QUIC libraries do.

use bytes::{BufMut, Bytes, BytesMut};
use rstest::rstest;
use sansio::Protocol;

use super::allocator::Meter;
use super::event_limit_test::subscribe;
use super::moq_session_test_common::*;
use super::request_stream_limits_test::{large_params, updates};
use crate::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use crate::codec::{
    MoQControlCodec, MoQObjectStreamCodec, MoQObjectStreamWriter, ObjectStreamItem,
};
use crate::framer::{Datagram, FrameType, SubgroupHeader, parse_datagram};
use crate::message::Setup;
use crate::object::{
    BeginSubgroupOptions, ObjectHeader, ObjectReceiver, SubgroupIdFormat, TrackConsumer,
};
use crate::property::{Extensions, PropertyValue, encode_properties};
use crate::session::request_stream::MAX_UNREAD_REQUEST_BYTES;
use crate::settings::{BufferingThresholds, EventSettings, MoQSettings};
use crate::transport::{StreamId, TransportAction, TransportInput, TransportType};
use crate::{Event, RequestId, Role, Version};

use RequestId::Local;
use Role::{Client, Server};
use Version::{Draft18, Draft22};

const KIB: usize = 1 << 10;
/// What `bytes` needs to count the owners of a buffer, and a little more.
const SMALL: usize = 100;
/// For one object.
const MAX_PROPERTIES: usize = 64 * KIB;

/// Hands `data` over in pieces, and each of them is in a buffer with so many bytes.
fn pieces(data: &[u8], piece: usize, buffer: usize) -> impl Iterator<Item = Bytes> {
    data.chunks(piece)
        .map(move |piece| in_buffer(piece, buffer))
}

/// A slice of a buffer with so many bytes.
fn in_buffer(data: &[u8], buffer: usize) -> Bytes {
    let mut all = BytesMut::with_capacity(buffer.max(data.len()));
    all.put_slice(data);
    all.resize(buffer.max(data.len()), 0);
    all.freeze().slice(..data.len())
}

/// A message of this type. Nobody looks into the body here.
fn message(frame_type: u8, body: usize) -> Vec<u8> {
    let len = u16::try_from(body).unwrap().to_be_bytes();
    let mut data = vec![frame_type, len[0], len[1]];
    data.resize(3 + body, 7);
    data
}

/// Properties with exactly so many bytes.
fn properties(len: usize) -> Extensions {
    let value = |len| (0x79, PropertyValue::Bytes(vec![7; len].into()));
    let whole = len.saturating_sub(100) / 8_000;
    (0..8_200)
        .rev()
        .map(|last| {
            let values = std::iter::repeat_n(8_000, whole).chain([last]);
            encode_properties(values.map(value)).unwrap()
        })
        .find(|extensions| extensions.len() == len)
        .unwrap()
}

/// The stream of a subgroup with the alias 7. Each object has properties with so many bytes and
/// this payload.
fn stream(version: Version, objects: &[(usize, &[u8])]) -> Vec<u8> {
    let mut data = BytesMut::new();
    let header = SubgroupHeader {
        track_alias: 7,
        group: 0,
        subgroup: SubgroupIdFormat::Zero,
        priority: None,
        options: BeginSubgroupOptions::default(),
        has_extensions: true,
    };
    let mut writer = MoQObjectStreamWriter::subgroup(&mut data, version, header);
    for (id, (len, payload)) in objects.iter().enumerate() {
        let mut header = ObjectHeader::new(0, id as u64).with_subgroup(0);
        if *len > 0 {
            header.extensions = properties(*len);
        }
        writer
            .write_object(&mut data, &header, payload.len() as u64)
            .unwrap();
        data.put_slice(payload);
    }
    data.to_vec()
}

// --- What is handed out

/// The last message has 4 bytes, and nobody keeps the others.
#[rstest]
#[case::small_pieces(1_200, 1_200)]
#[case::quinn(4 * KIB, 64 * KIB)]
#[case::quiche(16 * KIB, 16 * KIB)]
#[case::a_batch(64 * KIB, 64 * KIB)]
fn a_small_message_behind_a_large_one(#[case] piece: usize, #[case] buffer: usize) {
    let data = [message(0x20, 60_000), message(0x21, 4)].concat();
    let meter = Meter::new();
    let mut codec = MoQControlCodec::new();
    let mut last = None;
    for piece in pieces(&data, piece, buffer) {
        codec.push(piece);
        while let Some((raw, message)) = codec.poll_raw_frame().unwrap() {
            assert_eq!(message.len(), raw.body.len() + 3);
            last = Some(raw);
        }
    }
    assert_eq!(last.as_ref().map(|raw| raw.body.len()), Some(4));
    assert!(meter.live() < SMALL, "{}", meter.live());
}

/// Properties of 60 KB, then a payload of one byte. Or many objects, of which one is kept.
#[rstest]
#[case::small_pieces(1_200, 1_200)]
#[case::quinn(4 * KIB, 64 * KIB)]
#[case::quiche(16 * KIB, 16 * KIB)]
#[case::a_batch(64 * KIB, 64 * KIB)]
fn a_small_payload(
    #[case] piece: usize,
    #[case] buffer: usize,
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_behind_properties: bool,
) {
    let data = if is_behind_properties {
        stream(version, &[(60_000, b"x")])
    } else {
        stream(version, &[(0, &b"abcd"[..]); 1_000])
    };
    let meter = Meter::new();
    let mut codec = MoQObjectStreamCodec::new(version, MAX_PROPERTIES);
    let mut last = Bytes::new();
    for piece in pieces(&data, piece, buffer) {
        codec.push(piece);
        while let Some(item) = codec.poll_item().unwrap() {
            if let ObjectStreamItem::Payload(payload) = item {
                last = payload;
            }
        }
    }
    assert!(!last.is_empty());
    assert!(meter.live() < SMALL, "{}", meter.live());
}

#[test]
fn a_datagram_in_a_batch() {
    let data = [&[0, 7, 0, 0, 0x80][..], b"abcd"].concat();
    let meter = Meter::new();
    let datagram = parse_datagram(&in_buffer(&data, 64 * KIB)).unwrap();
    let Datagram::Object { payload, .. } = &datagram else {
        panic!("{datagram:?}");
    };
    assert_eq!(&payload[..], b"abcd");
    assert!(meter.live() < SMALL, "{}", meter.live());
}

// --- What waits for more

/// At most `max(2 * L, T)` stays, and `max(2 * L, T) + T + 2 * L` while two pieces are joined. `L`:
/// the most undecoded bytes, `T`: the buffer of the transport.
struct Bounds {
    meter: Meter,
    longest: usize,
    buffer: usize,
}

impl Bounds {
    fn new(buffer: usize) -> Self {
        Self {
            meter: Meter::new(),
            longest: 0,
            buffer,
        }
    }

    /// After each piece. `before`: undecoded bytes with the new piece. `after`: without what was
    /// decoded.
    fn check(&mut self, before: usize, after: usize) {
        self.longest = self.longest.max(before);
        let kept = (2 * self.longest).max(self.buffer);
        let peak = kept + self.buffer + 2 * self.longest;
        let meter = &self.meter;
        assert!(
            meter.live() <= 2 * after + SMALL,
            "{} for {after}",
            meter.live()
        );
        assert!(
            meter.peak() <= peak + 3 * SMALL,
            "{} of {peak}",
            meter.peak()
        );
    }
}

/// The largest message, and the largest header of an object.
#[rstest]
fn a_large_element_in_pieces(
    #[values(61, 1_200, 4_096, 16_384)] piece: usize,
    // The last one is larger than twice the element.
    #[values(0, 64 * KIB, 200 * KIB)] buffer: usize,
) {
    let buffer = buffer.max(piece);
    let data = message(0x20, 65_535);
    let mut codec = MoQControlCodec::new();
    let mut bounds = Bounds::new(buffer);
    for piece in pieces(&data, piece, buffer) {
        let before = codec.buffered() + piece.len();
        codec.push(piece);
        // Dropped at once.
        while codec.poll_raw_frame().unwrap().is_some() {}
        bounds.check(before, codec.buffered());
    }
    assert!(bounds.longest >= 65_538 && codec.buffered() == 0);

    let data = stream(Draft22, &[(MAX_PROPERTIES, b"x"), (10, b"y")]);
    let mut codec = MoQObjectStreamCodec::new(Draft22, MAX_PROPERTIES);
    let mut bounds = Bounds::new(buffer);
    for piece in pieces(&data, piece, buffer) {
        let before = codec.buffered() + piece.len();
        codec.push(piece);
        while codec.poll_item().unwrap().is_some() {}
        bounds.check(before, codec.buffered());
    }
    assert!(bounds.longest >= MAX_PROPERTIES && codec.buffered() == 0);
}

// --- In a session

/// What the peer has said, in a large buffer of the transport.
fn input(solo: &mut Solo, stream_id: StreamId, data: &[u8]) {
    solo.input(TransportInput::StreamData {
        stream_id,
        data: in_buffer(data, 64 * KIB),
        fin: false,
    });
}

fn undecoded_bytes(solo: &Solo) -> usize {
    let leftovers = solo.end.session.leftovers();
    let found = leftovers
        .iter()
        .find(|(name, _)| *name == "undecoded bytes");
    found.map_or(0, |(_, bytes)| *bytes)
}

/// Streams that stop in the middle of an object, or even before the first one.
#[rstest]
fn streams_with_an_unfinished_header(
    #[values(Draft18, Draft22)] version: Version,
    #[values(1, 3, 1_000)] len: usize,
) {
    const STREAMS: u64 = 1_024;
    let data = stream(version, &[(2_000, b"x")]);
    let mut solo = Solo::connected(version, Client);
    solo.give_credit();
    let request = subscribe_solo(&mut solo, 0, "a", None);
    accept(&mut solo, request, 7);
    let meter = Meter::new();
    for id in 0..STREAMS {
        let stream_id = StreamId::Peer(10 + id);
        solo.input(TransportInput::NewUniStream { stream_id });
        input(&mut solo, stream_id, &data[..len]);
    }
    solo.assert_open();
    let each = meter.live() / STREAMS as usize;
    // A stream has a fixed size, too, here and in the lists of this test.
    assert!(each < 2 * len + 1_600, "{each}");
}

/// They count, but not as what the application can read, and other streams go on.
#[rstest]
fn unfinished_headers_are_reported(#[values(Draft18, Draft22)] version: Version) {
    let settings = MoQSettings::default()
        .with_events(EventSettings::default().with_stats(true))
        .with_buffering_thresholds(BufferingThresholds::default().with_per_session_receive(800));
    let mut solo = Solo::with(
        version,
        Client,
        TransportType::Quic,
        Setup::default(),
        settings,
    );
    let solo = solo.as_mut().unwrap();
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.give_credit();
    let request = subscribe_solo(solo, 0, "a", None);
    accept(solo, request, 7);
    let data = stream(version, &[(400, b"x")]);
    for id in 10..13 {
        solo.uni(StreamId::Peer(id), &data[..300], false);
    }
    // The header of a stream is decoded. Nothing of it waits.
    let header = stream(version, &[]).len();
    let undecoded = 3 * (300 - header);
    assert_eq!(undecoded_bytes(solo), undecoded);

    solo.data(StreamId::Peer(10), &data[300..], true);
    assert_eq!(undecoded_bytes(solo), undecoded / 3 * 2);
    // Another stream goes on.
    solo.uni(StreamId::Peer(20), &subgroup_of(7, 1, 5), false);
    assert_eq!(Received::of(&solo.end.data, Local(0)).streams.len(), 4);
    solo.input(TransportInput::ResetStream {
        stream_id: StreamId::Peer(11),
        code: ResetStreamErrorCode::CANCELLED,
    });
    assert_eq!(undecoded_bytes(solo), undecoded / 3);
    let reported = solo.end.optional.iter().filter_map(|event| match event {
        Event::Buffered { undecoded, .. } => Some(*undecoded),
        _ => None,
    });
    assert_eq!(reported.collect::<Vec<_>>(), [undecoded, undecoded / 3]);
    solo.assert_open();
}

#[rstest]
fn a_limit_for_the_properties_of_an_object(#[values(Draft18, Draft22)] version: Version) {
    for (len, is_open) in [(100, true), (101, false)] {
        let settings = MoQSettings::default().with_max_object_properties(100);
        let quic = TransportType::Quic;
        let mut solo = Solo::with(version, Client, quic, Setup::default(), settings).unwrap();
        solo.uni(CONTROL, &setup(version, Setup::default()), false);
        solo.give_credit();
        let request = subscribe_solo(&mut solo, 0, "a", None);
        accept(&mut solo, request, 7);
        // Only the length has come.
        let data = stream(version, &[(len, b"x")]);
        solo.uni(StreamId::Peer(10), &data[..data.len() - len - 2], false);
        assert_eq!(solo.end.close.is_none(), is_open, "{len}");
    }
}

/// A large buffer does not go on with a stream that has little in it.
#[rstest]
fn a_stream_that_is_something_else_now(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::new(version, Server);
    let meter = Meter::new();
    let request = raw_subscribe(version, 0);
    let ids = (1..11).map(StreamId::Peer);
    for (index, stream_id) in ids.clone().enumerate() {
        solo.input(TransportInput::NewBidiStream { stream_id });
        let request = raw_subscribe(version, 2 * index as u64);
        // And the beginning of the next message.
        input(&mut solo, stream_id, &[&request[..], &[2, 0]].concat());
    }
    // Nobody has looked at them: these are still the buffers of the transport.
    assert!(meter.live() > 10 * 64 * KIB, "{}", meter.live());
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.assert_open();
    let each = meter.live() / 10;
    assert!(each < 6 * KIB + request.len(), "{each}");
}

/// The application is behind with its events, and the peer goes on for as long as the session reads.
/// That is as much as `MoQSettings` says, also when the requests can be read afterwards. `is_early`:
/// it is the setup that they wait for. `has_ended`: the connection has, so the transport hands over
/// what it has, although the session has stopped reading.
#[rstest]
fn requests_that_nobody_reads(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_early: bool,
    #[values(false, true)] has_ended: bool,
) {
    const STREAMS: u64 = 50;
    const PIECE: usize = 4 * KIB;
    // And what the session, the events and this test have for each stream.
    const MOST: usize = 2 * (MAX_UNREAD_REQUEST_BYTES + PIECE) + 6 * KIB;
    let mut server = if is_early {
        Solo::new(version, Server)
    } else {
        let mut server = Solo::connected(version, Server);
        server.end.session.set_max_events(1);
        server.set_takes_events(false);
        server.bidi(StreamId::Peer(1), &subscribe(version, 0), false);
        server
    };
    server.take_actions();
    // A request, and more behind it than anybody wants to keep.
    let meter = Meter::new();
    for index in 1..=STREAMS {
        let stream_id = StreamId::Peer(4 * index + 1);
        server.input(TransportInput::NewBidiStream { stream_id });
        let first = 2 * (STREAMS + 1) + 20 * index;
        let more = updates(version, FrameType::Subscribe, first, 10, &large_params());
        let data = [&subscribe(version, index)[..], &more].concat();
        let pause = TransportAction::SetReadable {
            stream_id,
            enabled: false,
        };
        let mut pieces = data.chunks(PIECE);
        while !server.take_actions().contains(&pause) {
            let piece = pieces.next().expect("the session has to stop");
            input(&mut server, stream_id, piece);
        }
        if has_ended {
            // The transport has all of this already.
            for piece in pieces {
                input(&mut server, stream_id, piece);
            }
            server.data(stream_id, &[], true);
        }
    }
    let each = meter.live() / STREAMS as usize;
    assert!(each < MOST, "{each}");
    if has_ended {
        let code = Some(SessionCloseErrorCode::new(77));
        server.input(TransportInput::SessionEnd { code });
        server.set_takes_events(true);
        assert_eq!(server.end.closed(), code.map(|code| (code, true)));
        return;
    }
    assert!(each > MAX_UNREAD_REQUEST_BYTES, "{each}");

    if is_early {
        server.end.session.set_max_events(1);
        server.set_takes_events(false);
        server.uni(CONTROL, &setup(version, Setup::default()), false);
    }
    for _ in 0..STREAMS / 2 {
        server.end.session.poll_event().unwrap();
        server.take_actions();
        let each = meter.live() / STREAMS as usize;
        assert!(each < MOST, "{each}");
    }
    server.assert_open();
}

/// The same at the end for messages behind a request that the application has, and for streams with
/// objects that come before the setup. What the peer says first is there, and the end is a clean one.
#[rstest]
fn messages_and_early_objects_at_the_end(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_early: bool,
) {
    const PIECE: usize = 4 * KIB;
    let settings = MoQSettings::default().with_buffering_thresholds(
        BufferingThresholds::default().with_per_stream_receive(MAX_UNREAD_REQUEST_BYTES),
    );
    let quic = TransportType::Quic;
    let mut server = Solo::with(version, Server, quic, Setup::default(), settings).unwrap();
    let payload = vec![7; 200 * KIB];
    let (stream_id, data) = if is_early {
        let stream_id = StreamId::Peer(10);
        server.input(TransportInput::NewUniStream { stream_id });
        (stream_id, stream(version, &[(0, &payload[..])]))
    } else {
        server.uni(CONTROL, &setup(version, Setup::default()), false);
        let stream_id = StreamId::Peer(1);
        server.bidi(stream_id, &subscribe(version, 0), false);
        // Nobody accepts the request, so its updates have to wait.
        let more = updates(version, FrameType::Subscribe, 2, 20, &large_params());
        (stream_id, more.to_vec())
    };
    let events = server.end.events.len();
    let meter = Meter::new();
    for piece in data.chunks(PIECE) {
        input(&mut server, stream_id, piece);
    }
    server.data(stream_id, &[], true);
    let most = 2 * (MAX_UNREAD_REQUEST_BYTES + PIECE) + 6 * KIB;
    assert!(meter.live() < most, "{}", meter.live());
    if is_early {
        server.uni(CONTROL, &setup(version, Setup::default()), false);
    }
    assert!(server.end.events.len() >= events);
    let code = Some(SessionCloseErrorCode::new(77));
    server.input(TransportInput::SessionEnd { code });
    assert_eq!(server.end.closed(), code.map(|code| (code, true)));
}

/// The same for a message that is under way when the application gets behind.
#[rstest]
fn a_large_request_that_nobody_reads(#[values(Draft18, Draft22)] version: Version) {
    const PIECE: usize = 4 * KIB;
    let mut server = Solo::connected(version, Server);
    server.end.session.set_max_events(1);
    let data = message(0x03, 65_000);
    let (first, rest) = data.split_at(60_000);
    let (one, two) = (StreamId::Peer(1), StreamId::Peer(5));
    let meter = Meter::new();
    server.input(TransportInput::NewBidiStream { stream_id: one });
    for piece in first.chunks(PIECE) {
        input(&mut server, one, piece);
    }
    server.set_takes_events(false);
    server.bidi(two, &raw_subscribe(version, 0), false);
    server.take_actions();
    input(&mut server, one, &rest[..PIECE]);
    let pause = TransportAction::SetReadable {
        stream_id: one,
        enabled: false,
    };
    assert!(server.take_actions().contains(&pause));
    let most = 2 * (64 * KIB + PIECE) + 6 * KIB;
    assert!(meter.live() < most, "{}", meter.live());
    server.assert_open();
}

/// Whoever sends an object in tiny pieces must not get more than the limit, or nearly so.
#[rstest]
fn pieces_of_an_object_take_little_more_than_its_payload(#[values(1, 10, 100, 1200)] piece: usize) {
    const LENGTH: usize = 1 << 20;
    let mut receiver = ObjectReceiver::new(LENGTH);
    let mut give = |item| receiver.consume(Local(0), item).unwrap();
    give(begin(A, 1));
    give(object(A, 1, 0, LENGTH as u64, std::time::Instant::now()));
    let meter = Meter::new();
    let data = vec![7; piece];
    for _ in 0..LENGTH / piece {
        // The codec hands out copies.
        give(payload(A, &data));
    }
    let (live, peak) = (meter.live(), meter.peak());
    assert!(live <= 2 * LENGTH + SMALL, "{live} bytes");
    assert!(peak <= 3 * LENGTH + SMALL, "{peak} bytes");
}
