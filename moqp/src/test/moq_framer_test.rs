//! The bytes in these tests are written by hand from the text of each draft,
//! not taken from another implementation.

use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};

use super::{code, hex, is_api_error};
use crate::code::{PublishDoneStatusCode, RequestErrorCode, SessionCloseErrorCode};
use crate::codec::MoQControlCodec;
use crate::compat18::JoiningStart;
use crate::filter::{LocationFilter, RangeFilter, RangeFilterType};
use crate::framer::*;
use crate::message::{
    Fetch, FetchOk, Goaway, Namespace, NamespaceDone, PublishBlocked, PublishDone,
    PublishNamespace, PublishNamespaceOk, PublishOk, PublishRequest, PublishStateNotify, Redirect,
    RequestError, RequestUpdateOk, Setup, SubscribeNamespace, SubscribeNamespaceOk, SubscribeOk,
    SubscribeRequest, SubscribeTracks, SubscribeTracksOk, TrackStatus, TrackStatusOk,
};
use crate::parameter::{
    AuthToken, FetchParameters, FillParameters, GroupOrder, PublishOkParameters, PublishParameters,
    RequestUpdateParameters, SubscribeParameters, SubscribeTracksParameters, TrackStatusParameters,
};
use crate::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use crate::varint::Cursor;
use crate::{Error, Version};

const VIOLATION: SessionCloseErrorCode = SessionCloseErrorCode::PROTOCOL_VIOLATION;
const FORMATTING: SessionCloseErrorCode = SessionCloseErrorCode::KEY_VALUE_FORMATTING_ERROR;
use Version::{Draft18, Draft22};

pub(super) struct Vector {
    pub(super) context: StreamContext,
    pub(super) frame: Frame,
    pub(super) frame_type: u64,
    pub(super) body: Bytes,
}

fn on(request: FrameType) -> StreamContext {
    StreamContext::Request {
        request,
        update: false,
    }
}

fn updating(request: FrameType) -> StreamContext {
    StreamContext::Request {
        request,
        update: true,
    }
}

fn millis(millis: u64) -> Option<Duration> {
    Some(Duration::from_millis(millis))
}

fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

/// `02 01 'a 01 'b` on the wire.
fn namespace() -> TrackNamespace {
    TrackNamespace::new(["a", "b"])
}

/// The same with `01 'v` behind it.
fn track() -> FullTrackName {
    FullTrackName::new(namespace(), "v")
}

/// `03 01 'x`
fn token() -> AuthToken {
    AuthToken::UseValue {
        token_type: 1,
        token_value: "x".into(),
    }
}

/// One or more for every message of the version.
pub(super) fn vectors(version: Version) -> Vec<Vector> {
    let v22 = version == Draft22;
    let pick = |at_22: &'static str, at_18: &'static str| if v22 { at_22 } else { at_18 };
    let mut vectors = Vec::new();
    let mut add = |context, frame, frame_type, body: &str| {
        vectors.push(Vector {
            context,
            frame,
            frame_type,
            body: hex(body),
        });
    };
    let none = StreamContext::None;

    add(
        none,
        Frame::Setup(Setup {
            path: Some("/a".into()),
            authority: Some("h".into()),
            moqt_implementation: Some("moqp".into()),
            max_auth_token_cache_size: Some(64),
            max_filter_ranges: v22.then_some(10),
            max_request_updates: v22.then_some(100),
            auth_tokens: vec![token()],
        }),
        0x2F00,
        pick(
            "01 02 '/a  02 03 03 01 'x  01 40  01 01 'h  01 0A  01 04 'moqp  01 64",
            "01 02 '/a  02 03 03 01 'x  01 40  01 01 'h  02 04 'moqp",
        ),
    );
    add(none, Frame::Setup(Setup::default()), 0x2F00, "");

    add(
        none,
        Frame::Goaway {
            goaway: Goaway::new("moqt:", millis(1000)),
            request_id: (!v22).then_some(12),
        },
        0x10,
        pick("05 'moqt: 83E8", "05 'moqt: 83E8 0C"),
    );
    add(
        on(FrameType::Subscribe),
        Frame::Goaway {
            goaway: Goaway::default(),
            request_id: None,
        },
        0x10,
        "00 00",
    );

    let fill = FillParameters {
        filter: Some(LocationFilter::RelativeStart(2)),
        priority: Some(1),
        group_order: Some(GroupOrder::OldestFirst),
        fill_timeout: millis(250),
        range_filters: vec![],
    };
    add(
        none,
        Frame::Subscribe {
            request_id: 4,
            subscribe: SubscribeRequest {
                full_track_name: track(),
                params: SubscribeParameters {
                    filter: Some(LocationFilter::AbsoluteStartGroupEnd {
                        start: at(5, 6),
                        end_group: 7,
                    }),
                    forward: Some(false),
                    priority: Some(200),
                    group_order: Some(GroupOrder::NewestFirst),
                    object_delivery_timeout: millis(500),
                    subgroup_delivery_timeout: millis(0),
                    rendezvous_timeout: millis(1000),
                    fill: v22.then_some(fill),
                    new_group_request: Some(3),
                    include_properties: v22.then_some(false),
                    range_filters: if v22 {
                        vec![RangeFilter::new(RangeFilterType::Subgroup, hex("00 05"))]
                    } else {
                        vec![]
                    },
                    auth_tokens: vec![token()],
                },
            },
        },
        0x03,
        pick(
            "04  02 01 'a 01 'b  01 'v  0C
             02 81F4  01 03 03 01 'x  01 83E8  02 00  0A 00  10 C8
             01 03 05 06 02  01 02
             01 0B 04 0A 80FA 16 01 01 01 02 01 01
             02 02 00 05  0D 03  03 00",
            "04  02 01 'a 01 'b  01 'v  09
             02 81F4  01 03 03 01 'x  01 83E8  02 00  0A 00  10 C8
             01 04 04 05 06 02  01 02
             10 03",
        ),
    );
    add(
        none,
        Frame::Subscribe {
            request_id: 0,
            subscribe: SubscribeRequest::new(track()),
        },
        0x03,
        "00  02 01 'a 01 'b  01 'v  00",
    );
    for (filter, at_22, at_18) in [
        (LocationFilter::RelativeStart(0), "01 00", "01 01"),
        (LocationFilter::NextObject, "05", "01 02"),
        (
            LocationFilter::AbsoluteStart(at(5, 6)),
            "02 05 06",
            "03 03 05 06",
        ),
    ] {
        let subscribe = SubscribeRequest::new(track())
            .with_params(SubscribeParameters::default().with_filter(filter));
        let request_id = 0;
        let body = format!("00  02 01 'a 01 'b  01 'v  01 21 {}", pick(at_22, at_18));
        add(
            none,
            Frame::Subscribe {
                request_id,
                subscribe,
            },
            0x03,
            &body,
        );
    }

    add(
        on(FrameType::Subscribe),
        Frame::SubscribeOk {
            track_alias: 7,
            subscribe_ok: SubscribeOk {
                largest: Some(at(3, 9)),
                expires: millis(60_000),
                extensions: hex("0E 05 14 02"),
            },
        },
        0x04,
        "07  02 08 C0EA60 01 03 09  0E 05 14 02",
    );

    let mut publish = PublishRequest::new(track());
    publish.expires = millis(1000);
    publish.largest = Some(at(1, 2));
    publish.params.forward = Some(true);
    if v22 {
        publish.params.filter = Some(LocationFilter::NextObject);
    }
    add(
        none,
        Frame::Publish {
            request_id: 1,
            track_alias: 300,
            publish,
        },
        0x1D,
        pick(
            "01  02 01 'a 01 'b  01 'v  812C  04 08 83E8 01 01 02 07 01 11 05",
            "01  02 01 'a 01 'b  01 'v  812C  03 08 83E8 01 01 02 07 01",
        ),
    );
    add(
        on(FrameType::Publish),
        Frame::PublishOk(PublishOk {
            expires: millis(1000),
            params: if v22 {
                PublishOkParameters::default()
            } else {
                PublishOkParameters {
                    filter: Some(LocationFilter::RelativeStart(0)),
                    forward: Some(true),
                    priority: Some(5),
                    group_order: Some(GroupOrder::OldestFirst),
                    ..PublishOkParameters::default()
                }
            },
        }),
        0x07,
        pick("01 08 83E8", "05 08 83E8 08 01 10 05 01 01 01 01 01"),
    );
    add(
        on(FrameType::Publish),
        Frame::PublishDone {
            stream_count: Some(5),
            publish_done: PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "end"),
        },
        0x0B,
        "02 05 03 'end",
    );
    add(
        on(FrameType::Publish),
        Frame::PublishDone {
            stream_count: None,
            publish_done: PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, ""),
        },
        0x0B,
        "00 FFFFFFFFFFFFFFFFFF 00",
    );
    if v22 {
        add(
            on(FrameType::Subscribe),
            Frame::PublishStateNotify(PublishStateNotify {
                largest: None,
                forward: Some(false),
                filter: Some(LocationFilter::AbsoluteStart(at(3, 0))),
            }),
            0x22,
            "02 10 00 11 02 03 00",
        );
    }

    let mut fetch = Fetch::new(track()).with_params(FetchParameters::default().with_filter(
        LocationFilter::AbsoluteRange {
            start: at(1, 2),
            end: at(4, 9),
        },
    ));
    if v22 {
        let filter = RangeFilter::new(RangeFilterType::ObjectProperty, hex("00 3C 05"));
        fetch.params.range_filters = vec![filter];
        fetch.params.include_properties = Some(true);
    } else {
        fetch.params.fill_timeout = millis(100);
        fetch.params.priority = Some(10);
        fetch.params.group_order = Some(GroupOrder::OldestFirst);
    }
    add(
        none,
        Frame::Fetch {
            request_id: 6,
            fetch,
        },
        0x16,
        pick(
            "06  02 01 'a 01 'b  01 'v  03 21 04 01 02 03 09  07 03 00 3C 05  0D 01",
            // The end is one past the last object.
            "06 01  02 01 'a 01 'b  01 'v  01 02  04 0A  03 0A 64  16 0A  02 01",
        ),
    );
    if !v22 {
        for (start, body) in [
            (JoiningStart::Relative(3), "08 02 06 03 00"),
            (JoiningStart::Absolute(3), "08 03 06 03 00"),
        ] {
            add(
                none,
                Frame::JoiningFetch {
                    request_id: 8,
                    joining_request_id: 6,
                    start,
                    params: FetchParameters::default(),
                },
                0x16,
                body,
            );
        }
    }
    let fetch_ok = FetchOk::new(at(4, 9), true).with_extensions(hex("04 83E8"));
    add(
        on(FrameType::Fetch),
        Frame::FetchOk(fetch_ok),
        0x18,
        pick("01 04 09 00 04 83E8", "01 04 0A 00 04 83E8"),
    );

    add(
        none,
        Frame::TrackStatus {
            request_id: 2,
            track_status: TrackStatus {
                full_track_name: track(),
                params: TrackStatusParameters {
                    include_properties: v22.then_some(true),
                    auth_tokens: vec![],
                },
            },
        },
        0x0D,
        pick(
            "02  02 01 'a 01 'b  01 'v  01 35 01",
            "02  02 01 'a 01 'b  01 'v  00",
        ),
    );
    add(
        on(FrameType::TrackStatus),
        Frame::TrackStatusOk(TrackStatusOk {
            largest: Some(at(3, 9)),
            track_properties: hex("30 01"),
        }),
        0x07,
        "01 09 03 09  30 01",
    );

    add(
        none,
        Frame::PublishNamespace {
            request_id: 2,
            publish_namespace: PublishNamespace {
                track_namespace: namespace(),
                auth_tokens: vec![token()],
            },
        },
        0x06,
        "02  02 01 'a 01 'b  01 03 03 03 01 'x",
    );
    add(
        on(FrameType::PublishNamespace),
        Frame::PublishNamespaceOk(PublishNamespaceOk {
            expires: millis(1000).filter(|_| v22),
        }),
        0x07,
        pick("01 08 83E8", "00"),
    );
    add(
        none,
        Frame::SubscribeNamespace {
            request_id: 2,
            subscribe_namespace: SubscribeNamespace::new(TrackNamespace::new(["a"])),
        },
        0x50,
        "02  01 01 'a  00",
    );
    add(
        on(FrameType::SubscribeNamespace),
        Frame::SubscribeNamespaceOk(SubscribeNamespaceOk::default()),
        0x07,
        "00",
    );
    let mut subscribe_tracks = SubscribeTracks::new(TrackNamespace::new(["a"]))
        .with_params(SubscribeTracksParameters::default().with_forward(false));
    if v22 {
        subscribe_tracks.params.group_order = Some(GroupOrder::NewestFirst);
        let filter = RangeFilter::new(RangeFilterType::TrackProperty, "");
        subscribe_tracks.params.range_filters = vec![filter];
    }
    add(
        none,
        Frame::SubscribeTracks {
            request_id: 2,
            subscribe_tracks,
        },
        0x51,
        pick(
            "02  01 01 'a  03 10 00 12 02 07 00",
            "02  01 01 'a  01 10 00",
        ),
    );
    add(
        on(FrameType::SubscribeTracks),
        Frame::SubscribeTracksOk(SubscribeTracksOk::default()),
        0x07,
        "00",
    );

    add(
        on(FrameType::Subscribe),
        Frame::RequestUpdate {
            request_id: 8,
            params: RequestUpdateParameters {
                forward: Some(true),
                priority: Some(5),
                ..RequestUpdateParameters::default()
            },
        },
        0x02,
        "08 02 10 01 10 05",
    );
    add(
        on(FrameType::SubscribeNamespace),
        Frame::RequestUpdate {
            request_id: 8,
            params: RequestUpdateParameters {
                track_namespace_prefix: Some(TrackNamespace::new(["b"])),
                ..RequestUpdateParameters::default()
            },
        },
        0x02,
        "08 01 34 01 01 'b",
    );
    add(
        updating(FrameType::Subscribe),
        Frame::RequestUpdateOk(RequestUpdateOk {
            largest: Some(at(3, 9)),
            expires: millis(1000),
        }),
        0x07,
        "02 08 83E8 01 03 09",
    );

    let mut error = RequestError::new(RequestErrorCode::DOES_NOT_EXIST, "no");
    let context = on(FrameType::Subscribe);
    add(
        context,
        Frame::RequestError(error.clone()),
        0x05,
        "10 00 02 'no",
    );
    error.retry_interval = millis(1000);
    add(
        context,
        Frame::RequestError(error.clone()),
        0x05,
        "10 83E9 02 'no",
    );
    error.error_code = RequestErrorCode::REDIRECT;
    error.retry_interval = millis(0);
    error.redirect = Some(Box::new(Redirect::new("moqt:", track())));
    add(
        context,
        Frame::RequestError(error),
        0x05,
        "34 01 02 'no  05 'moqt:  02 01 'a 01 'b  01 'v",
    );

    let suffix = TrackNamespace::new(["b"]);
    add(
        on(FrameType::SubscribeNamespace),
        Frame::Namespace(Namespace::new(suffix.clone())),
        0x08,
        "01 01 'b",
    );
    add(
        on(FrameType::SubscribeNamespace),
        Frame::NamespaceDone(NamespaceDone::new(suffix.clone())),
        0x0E,
        "01 01 'b",
    );
    add(
        on(FrameType::SubscribeTracks),
        Frame::PublishBlocked(PublishBlocked::new(suffix, "v")),
        0x0F,
        "01 01 'b 01 'v",
    );
    vectors
}

fn parse(
    version: Version,
    context: StreamContext,
    frame_type: u64,
    body: Bytes,
) -> Result<Frame, SessionCloseErrorCode> {
    parse_frame(version, context, &RawFrame { frame_type, body }).map_err(code)
}

#[test]
fn messages_match_the_drafts() {
    for &version in Version::ALL {
        for vector in vectors(version) {
            let Vector {
                context,
                frame,
                frame_type,
                body,
            } = vector;
            let parsed = parse(version, context, frame_type, body.clone());
            assert_eq!(parsed.as_ref(), Ok(&frame), "{version:?}");

            let mut buf = BytesMut::new();
            write_frame(&mut buf, version, context, frame.clone()).unwrap();
            let (raw, _) = parse_raw_frame(&mut Cursor::new(&buf.freeze())).unwrap();
            assert_eq!(raw.frame_type, frame_type, "{version:?} {frame:?}");
            assert_eq!(raw.body, body, "{version:?} {frame:?}");
        }
    }
}

#[test]
fn every_message_has_a_vector() {
    // The message types of section 9 of draft 22; 18 has all but the last.
    let mut types = vec![
        0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x0B, 0x0D, 0x0E, 0x0F, 0x10, 0x16, 0x18, 0x1D,
        0x50, 0x51, 0x2F00,
    ];
    for version in [Draft18, Draft22] {
        if version == Draft22 {
            types.push(0x22);
        }
        types.sort_unstable();
        let mut seen: Vec<_> = vectors(version).iter().map(|v| v.frame_type).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen, types);
        for frame_type in 0..0x3000 {
            if !types.contains(&frame_type) {
                // Also reserved values, 0x1E, and 0x22 at draft 18.
                let context = on(FrameType::Subscribe);
                let result = parse(version, context, frame_type, hex("00"));
                assert_eq!(result, Err(VIOLATION), "{frame_type:#x}");
            }
        }
    }
}

#[test]
fn message_framing() {
    let mut buf = BytesMut::new();
    let error = Frame::RequestError(RequestError::new(RequestErrorCode::TIMEOUT, "ab"));
    write_frame(&mut buf, Draft22, StreamContext::None, error).unwrap();
    // Type, 16 bits of length, body.
    assert_eq!(buf, hex("05 0005 02 00 02 'ab"));
    buf.clear();
    let setup = Frame::Setup(Setup::default());
    write_frame(&mut buf, Draft22, StreamContext::None, setup).unwrap();
    assert_eq!(buf, hex("AF00 0000"));
}

#[test]
fn a_stream_cut_anywhere_gives_the_same_messages() {
    for &version in Version::ALL {
        for vector in vectors(version) {
            let mut stream = BytesMut::new();
            // Twice, so that a cut also falls between two messages.
            for _ in 0..2 {
                let frame = vector.frame.clone();
                write_frame(&mut stream, version, vector.context, frame).unwrap();
            }
            let stream = stream.freeze();
            for cut in 0..=stream.len() {
                let mut codec = MoQControlCodec::new();
                let mut frames = Vec::new();
                for part in [stream.slice(..cut), stream.slice(cut..)] {
                    codec.push(part);
                    while let Some(frame) = codec.poll_frame(version, vector.context).unwrap() {
                        frames.push(frame);
                    }
                }
                assert_eq!(frames, [vector.frame.clone(), vector.frame.clone()]);
                assert_eq!(codec.buffered(), 0);
            }
        }
    }
}

#[test]
fn length_that_does_not_match() {
    for &version in Version::ALL {
        for vector in vectors(version) {
            let Vector {
                context,
                frame,
                frame_type,
                body,
            } = vector;
            // Properties and options go up to the end, so some cuts are valid
            // there. They must never give the same message.
            for cut in 0..body.len() {
                let result = parse(version, context, frame_type, body.slice(..cut));
                match result {
                    Err(code) => assert!([VIOLATION, FORMATTING].contains(&code)),
                    Ok(other) => assert_ne!(other, frame),
                }
            }
            let mut longer = BytesMut::from(&body[..]);
            longer.put_u8(0);
            let result = parse(version, context, frame_type, longer.freeze());
            assert_eq!(result, Err(VIOLATION), "{frame:?}");
        }
    }
}

/// The lists of allowed parameters, from the sections on each parameter and on
/// each message. Every other parameter is refused.
#[rustfmt::skip]
fn allowed(version: Version) -> Vec<(Place, Vec<u64>)> {
    use {FrameType::*, Place::*};
    let mut lists: Vec<(Place, Vec<u64>)> = match version {
        Draft22 => vec![
            (Request(Subscribe), vec![0x02, 0x03, 0x04, 0x06, 0x10, 0x20, 0x21, 0x22, 0x23, 0x25, 0x26, 0x27, 0x28, 0x32, 0x35]),
            (Request(Publish), vec![0x02, 0x03, 0x06, 0x08, 0x09, 0x10, 0x20, 0x21, 0x22]),
            (Request(Fetch), vec![0x03, 0x0A, 0x20, 0x21, 0x22, 0x25, 0x26, 0x27, 0x28, 0x35]),
            (Request(TrackStatus), vec![0x03, 0x35]),
            (Request(PublishNamespace), vec![0x03]),
            (Request(SubscribeNamespace), vec![0x03]),
            (Request(SubscribeTracks), vec![0x03, 0x10, 0x22, 0x25, 0x26, 0x27, 0x28, 0x29, 0x35]),
            (RequestUpdate(Subscribe), vec![0x02, 0x03, 0x06, 0x10, 0x20, 0x21, 0x23, 0x25, 0x26, 0x27, 0x28, 0x32]),
            (RequestUpdate(Publish), vec![0x02, 0x03, 0x06, 0x10, 0x20, 0x21, 0x23, 0x25, 0x26, 0x27, 0x28, 0x32]),
            (RequestUpdate(Fetch), vec![0x03, 0x20]),
            (RequestUpdate(PublishNamespace), vec![0x03]),
            (RequestUpdate(SubscribeNamespace), vec![0x03, 0x34]),
            (RequestUpdate(SubscribeTracks), vec![0x03, 0x10, 0x29, 0x34]),
            (RequestOk(Subscribe), vec![0x08, 0x09]),
            (RequestOk(Publish), vec![0x08]),
            (RequestOk(PublishNamespace), vec![0x08]),
            (RequestOk(SubscribeNamespace), vec![0x08]),
            (RequestOk(SubscribeTracks), vec![0x08]),
            (PublishStateNotify, vec![0x09, 0x10, 0x21]),
            (InFillParameters, vec![0x0A, 0x20, 0x21, 0x22, 0x25, 0x26, 0x27, 0x28]),
        ],
        Draft18 => vec![
            (Request(Subscribe), vec![0x02, 0x03, 0x04, 0x06, 0x10, 0x20, 0x21, 0x22, 0x32]),
            (Request(Publish), vec![0x03, 0x08, 0x09, 0x10]),
            (Request(Fetch), vec![0x03, 0x0A, 0x20, 0x22]),
            (Request(TrackStatus), vec![0x03]),
            (Request(PublishNamespace), vec![0x03]),
            (Request(SubscribeNamespace), vec![0x03]),
            (Request(SubscribeTracks), vec![0x03, 0x10]),
            (RequestUpdate(Subscribe), vec![0x02, 0x03, 0x06, 0x10, 0x20, 0x21, 0x32]),
            (RequestUpdate(Publish), vec![0x02, 0x03, 0x06, 0x10, 0x20, 0x21, 0x32]),
            (RequestUpdate(Fetch), vec![0x02, 0x03, 0x06, 0x20]),
            (RequestUpdate(PublishNamespace), vec![0x02, 0x03, 0x06]),
            (RequestUpdate(SubscribeNamespace), vec![0x02, 0x03, 0x06, 0x34]),
            (RequestUpdate(SubscribeTracks), vec![0x02, 0x03, 0x06, 0x34]),
            (RequestOk(Subscribe), vec![0x08, 0x09]),
            (RequestOk(Publish), vec![0x02, 0x06, 0x08, 0x10, 0x20, 0x21, 0x22, 0x32]),
            (RequestOk(PublishNamespace), vec![]),
            (RequestOk(SubscribeNamespace), vec![]),
            (RequestOk(SubscribeTracks), vec![]),
            (PublishStateNotify, vec![]),
            (InFillParameters, vec![]),
        ],
    };
    // The same at both versions.
    lists.push((RequestOk(Fetch), vec![]));
    lists.push((RequestOk(TrackStatus), vec![0x09]));
    for request in [Subscribe, Publish, Fetch, TrackStatus, PublishNamespace, SubscribeNamespace, SubscribeTracks] {
        lists.push((RequestUpdateOk(request), vec![0x08, 0x09]));
    }
    lists
}

#[test]
fn allowed_parameters_match_the_drafts() {
    for &version in Version::ALL {
        for (place, list) in allowed(version) {
            for (wire, key) in TrackRequestParamKey::ALL {
                let expected = if list.contains(&wire) {
                    Allowed::Yes
                } else if place == Place::Request(FrameType::SubscribeTracks)
                    && is_param_allowed(version, key, Place::Request(FrameType::Subscribe))
                        == Allowed::Yes
                {
                    // Section 3.6.2 of draft 22 seems to allow them.
                    Allowed::Unclear
                } else {
                    Allowed::No
                };
                let actual = is_param_allowed(version, key, place);
                assert_eq!(actual, expected, "{version:?} {place:?} {key:?}");
            }
        }
    }
}

/// `body` follows the Request ID, namespace and name of a SUBSCRIBE.
fn subscribe_error(version: Version, params: &str) -> SessionCloseErrorCode {
    let body = hex(&format!("00 01 01 'a 01 'v {params}"));
    parse(version, StreamContext::None, 0x03, body).expect_err(params)
}

#[test]
fn bad_parameters() {
    for &version in Version::ALL {
        for (params, reason) in [
            ("01 05 00", "unknown"),
            ("01 809D 00", "reserved to test this"),
            ("01 08 01", "EXPIRES is not for SUBSCRIBE"),
            ("02 10 00 00 00", "FORWARD twice"),
            ("02 10 00 FFFFFFFFFFFFFFFFFF 00", "type over 2^64 - 1"),
            ("02 10 00", "one is missing"),
            ("01 10 02", "FORWARD is 2"),
            ("01 22 00", "GROUP_ORDER is 0"),
            ("01 22 03", "GROUP_ORDER is 3"),
        ] {
            assert_eq!(subscribe_error(version, params), VIOLATION, "{reason}");
        }
        // Alias type 4, a byte too many, no alias, nothing.
        for params in [
            "01 03 01 04",
            "01 03 03 02 05 00",
            "01 03 01 01",
            "01 03 00",
        ] {
            assert_eq!(subscribe_error(version, params), FORMATTING, "{params}");
        }
    }
    for (version, params, reason) in [
        (Draft22, "01 21 06", "unknown filter"),
        (Draft18, "01 21 01 05", "unknown filter"),
        (Draft18, "01 21 02 01 00", "longer than its content"),
        (Draft18, "01 21 01 03", "shorter than its content"),
        (Draft22, "01 21 03 02 00 FFFFFFFFFFFFFFFFFF", "end overflow"),
        (
            Draft18,
            "01 21 0C 04 02 00 FFFFFFFFFFFFFFFFFF",
            "end overflow",
        ),
        (Draft18, "01 23 01 00", "FILL_PARAMETERS is not in 18"),
        (Draft22, "01 23 03 01 10 01", "FORWARD in FILL_PARAMETERS"),
        (Draft22, "01 23 02 00 00", "longer than its content"),
    ] {
        assert_eq!(subscribe_error(version, params), VIOLATION, "{reason}");
    }
}

#[test]
fn parameters_that_may_repeat() {
    // Two tokens, then two SUBGROUP_FILTERs.
    let body = hex("00 01 01 'a 01 'v 04 03 02 02 07 00 02 02 08 22 01 01 00 01 02");
    let Ok(Frame::Subscribe { subscribe, .. }) = parse(Draft22, StreamContext::None, 0x03, body)
    else {
        panic!()
    };
    assert_eq!(
        subscribe.params.auth_tokens,
        [
            AuthToken::UseAlias { alias: 7 },
            AuthToken::UseAlias { alias: 8 }
        ]
    );
    assert_eq!(subscribe.params.range_filters.len(), 2);
}

#[test]
fn auth_tokens() {
    let tokens = [
        (AuthToken::Delete { alias: 9 }, "02 00 09"),
        (
            AuthToken::Register {
                alias: 9,
                token_type: 2,
                token_value: "tok".into(),
            },
            "06 01 09 02 'tok",
        ),
        (AuthToken::UseAlias { alias: 9 }, "02 02 09"),
        (
            AuthToken::UseValue {
                token_type: 2,
                token_value: Bytes::new(),
            },
            "02 03 02",
        ),
    ];
    for (token, encoded) in tokens {
        let body = hex(&format!("03 {encoded}"));
        let mut setup = Setup::default();
        setup.auth_tokens.push(token);
        let frame = Frame::Setup(setup);
        let parsed = parse(Draft22, StreamContext::None, 0x2F00, body.clone());
        assert_eq!(parsed.as_ref(), Ok(&frame));
        let mut buf = BytesMut::new();
        write_frame(&mut buf, Draft22, StreamContext::None, frame).unwrap();
        assert_eq!(buf[4..], body);
    }
}

#[test]
fn setup_options() {
    let setup = |version, body: &str| parse(version, StreamContext::None, 0x2F00, hex(body));
    for &version in Version::ALL {
        // Two reserved options 0x9D, one 0x11C, one more unknown one.
        let ignored = setup(version, "809D 01 'x 00 00 807F 05 01 00");
        assert_eq!(ignored, Ok(Frame::Setup(Setup::default())));
        for (body, expected) in [
            ("01 01 'a 00 01 'b", VIOLATION),
            ("04 01 00 01", VIOLATION),
            ("03 01 04", FORMATTING),
            ("01 02 'a", VIOLATION),
            ("04", VIOLATION),
            ("01 C10000", VIOLATION),
            ("01 01 FF", SessionCloseErrorCode::MALFORMED_PATH),
            ("05 01 FF", SessionCloseErrorCode::MALFORMED_AUTHORITY),
        ] {
            assert_eq!(setup(version, body), Err(expected), "{body}");
        }
    }
    // Options 6 and 8 mean nothing at 18.
    let body = "06 0A 02 64";
    assert_eq!(setup(Draft18, body), Ok(Frame::Setup(Setup::default())));
    assert_ne!(setup(Draft22, body), Ok(Frame::Setup(Setup::default())));
}

#[test]
fn names_have_limits() {
    let long = "61".repeat(4095);
    for &version in Version::ALL {
        let name = |body: &str| parse(version, StreamContext::None, 0x03, hex(body));
        assert!(name(&format!("00 01 8FFF {long} 01 'v 00")).is_ok());
        for body in [
            // Empty field, 33 fields, 4,097 bytes in a name and in a namespace.
            "00 02 01 'a 00 01 'v 00".to_owned(),
            format!("00 21 {} 01 'v 00", "0161".repeat(33)),
            format!("00 01 8FFF {long} 02 'vw 00"),
            format!("00 01 9001 {long} 6161 00 00"),
        ] {
            assert_eq!(name(&body), Err(VIOLATION));
        }
        assert!(name(&format!("00 20 {} 01 'v 00", "0161".repeat(32))).is_ok());
        // A namespace alone.
        let context = on(FrameType::SubscribeNamespace);
        let alone = |body: &str| parse(version, context, 0x08, hex(body));
        assert!(alone(&format!("01 9000 {long} 61")).is_ok());
        assert_eq!(alone(&format!("01 9001 {long} 6161")), Err(VIOLATION));
    }

    let refused = |namespace: Vec<Bytes>| {
        let frame = Frame::Namespace(Namespace::new(TrackNamespace(namespace)));
        let mut buf = BytesMut::from(&b"before"[..]);
        let error = write_frame(&mut buf, Draft22, StreamContext::None, frame).unwrap_err();
        assert_eq!(&buf[..], b"before");
        is_api_error(&error)
    };
    assert!(refused(vec![Bytes::new()]));
    assert!(refused(vec!["a".into(); 33]));
    assert!(refused(vec![vec![0; 4097].into()]));
}

#[test]
fn reasons_and_uris_have_limits() {
    let context = on(FrameType::Subscribe);
    let text = |len: usize| "61".repeat(len);
    for &version in Version::ALL {
        let error = |body: &str| parse(version, context, 0x05, hex(body));
        assert!(error(&format!("00 00 8400 {}", text(1024))).is_ok());
        let too_long = error(&format!("00 00 8401 {}", text(1025)));
        assert_eq!(too_long, Err(VIOLATION));
        // Not UTF-8: only a text for people, so it does not end the session.
        let Ok(Frame::RequestError(error)) = error("00 00 02 'a FF") else {
            panic!()
        };
        assert_eq!(error.reason_phrase, "a\u{FFFD}");

        let goaway = |body: &str| parse(version, context, 0x10, hex(body));
        assert!(goaway(&format!("A000 {} 00", text(8192))).is_ok());
        let too_long = goaway(&format!("A001 {} 00", text(8193)));
        assert_eq!(too_long, Err(VIOLATION));
    }

    // Ours is cut, between two characters: 341 times 3 bytes are 1023.
    let frame = Frame::RequestError(RequestError::new(
        RequestErrorCode::TIMEOUT,
        "\u{20AC}".repeat(500),
    ));
    let mut buf = BytesMut::new();
    write_frame(&mut buf, Draft22, context, frame).unwrap();
    assert_eq!(buf[3..7], hex("02 00 83FF"));
    assert_eq!(buf.len(), 7 + 1023);
    let frame = Frame::Goaway {
        goaway: Goaway::new("a".repeat(8193), None),
        request_id: None,
    };
    assert!(is_api_error(
        &write_frame(&mut buf, Draft22, context, frame).unwrap_err()
    ));
}

#[test]
fn request_ok_has_properties_only_for_track_status() {
    for request in [
        FrameType::Publish,
        FrameType::PublishNamespace,
        FrameType::SubscribeNamespace,
        FrameType::SubscribeTracks,
    ] {
        let result = parse(Draft22, on(request), 0x07, hex("00 30 01"));
        assert_eq!(result, Err(VIOLATION));
    }
    for context in [
        StreamContext::None,
        on(FrameType::Subscribe),
        on(FrameType::Fetch),
    ] {
        assert_eq!(parse(Draft22, context, 0x07, hex("00")), Err(VIOLATION));
    }
    let update = parse(Draft22, StreamContext::None, 0x02, hex("00 00"));
    assert_eq!(update, Err(VIOLATION));
}

#[test]
fn what_a_version_cannot_say_is_refused() {
    let refuse = |version, context, frame| {
        let mut buf = BytesMut::new();
        let error = write_frame(&mut buf, version, context, frame).unwrap_err();
        assert!(buf.is_empty());
        error
    };
    let none = StreamContext::None;
    let subscribe = |change: &dyn Fn(&mut SubscribeParameters)| {
        let mut subscribe = SubscribeRequest::new(track());
        change(&mut subscribe.params);
        Frame::Subscribe {
            request_id: 0,
            subscribe,
        }
    };
    let relative = subscribe(&|p| p.filter = Some(LocationFilter::RelativeStart(2)));
    let fill = subscribe(&|p| p.fill = Some(FillParameters::default()));
    let fetch = Fetch::new(track())
        .with_params(FetchParameters::default().with_filter(LocationFilter::RelativeStart(2)));
    let publish =
        PublishRequest::new(track()).with_params(PublishParameters::default().with_priority(1));
    for frame in [
        relative,
        fill,
        Frame::Fetch {
            request_id: 0,
            fetch,
        },
        Frame::Publish {
            request_id: 0,
            track_alias: 0,
            publish,
        },
        Frame::PublishStateNotify(PublishStateNotify::default()),
    ] {
        let error = refuse(Draft18, none, frame);
        assert!(matches!(error, Error::NotSupported(_)), "{error}");
    }
    let joining = Frame::JoiningFetch {
        request_id: 0,
        joining_request_id: 0,
        start: JoiningStart::Relative(0),
        params: FetchParameters::default(),
    };
    let error = refuse(Draft22, none, joining);
    assert!(matches!(error, Error::NotSupported(_)));

    // A hint is left out instead.
    let hint = subscribe(&|p| p.include_properties = Some(false));
    let mut buf = BytesMut::new();
    write_frame(&mut buf, Draft18, none, hint).unwrap();
    assert_eq!(buf, hex("03 0009 00 02 01 'a 01 'b 01 'v 00"));

    // The draft is not clear about this one.
    let mut tracks = SubscribeTracks::new(namespace());
    tracks.params.priority = Some(1);
    let tracks = Frame::SubscribeTracks {
        request_id: 0,
        subscribe_tracks: tracks,
    };
    assert!(is_api_error(&refuse(Draft22, none, tracks)));
    let body = hex("00 01 01 'a 01 20 01");
    assert!(parse(Draft22, none, 0x51, body).is_ok());

    // A filter that ends before it starts, a redirect without its code, and a
    // message over 65,535 bytes.
    let backwards = subscribe(&|p| {
        p.filter = Some(LocationFilter::AbsoluteStartGroupEnd {
            start: at(5, 0),
            end_group: 4,
        });
    });
    let mut redirect = RequestError::new(RequestErrorCode::TIMEOUT, "");
    redirect.redirect = Some(Box::default());
    let large = subscribe(&|p| {
        p.auth_tokens = vec![AuthToken::UseValue {
            token_type: 0,
            token_value: vec![0; 65_535].into(),
        }];
    });
    for frame in [backwards, Frame::RequestError(redirect), large] {
        assert!(is_api_error(&refuse(Draft22, none, frame)));
    }
}

#[test]
fn durations_round_up() {
    // Half a millisecond is not 0, which would mean "no timeout".
    let subscribe = SubscribeRequest::new(track()).with_params(
        SubscribeParameters::default().with_object_delivery_timeout(Duration::from_micros(500)),
    );
    let mut buf = BytesMut::new();
    let frame = Frame::Subscribe {
        request_id: 0,
        subscribe,
    };
    write_frame(&mut buf, Draft22, StreamContext::None, frame).unwrap();
    assert!(buf.ends_with(&hex("01 02 01")));
    // EXPIRES 0 is the same as none.
    let ok = parse(Draft22, on(FrameType::Publish), 0x07, hex("01 08 00"));
    assert_eq!(ok, Ok(Frame::PublishOk(PublishOk::default())));
}
