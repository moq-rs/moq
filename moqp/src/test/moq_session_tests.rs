use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use rstest::rstest;
use sansio::Protocol;

use super::hex;
use super::moq_session_test_common::*;
use crate::code::{
    PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode,
};
use crate::event_queue::{MAX_OPTIONAL_BYTES, MAX_OPTIONAL_EVENTS};
use crate::framer::{Frame, FrameType, StreamContext, write_padding_stream};
use crate::message::{
    ControlMessage, Goaway, PublishDone, PublishNamespace, PublishOk, PublishRequest, RequestError,
    RequestUpdateOk, Setup, SubscribeNamespace, SubscribeOk, SubscribeRequest, SubscribeTracks,
    TrackStatus,
};
use crate::object::{DataStreamId, TrackItem};
use crate::parameter::{AuthToken, RequestUpdateParameters};
use crate::session::peer_streams::MAX_EARLY_STREAMS;
use crate::session::range_filters::DEFAULT_MAX_FILTER_RANGES;
use crate::session::setup::{DEFAULT_MAX_REQUEST_UPDATES, is_authority, is_path};
use crate::session::streams::END_AFTER_CONTROL_STREAM;
use crate::settings::{BufferingThresholds, EventSettings, MoQSettings};
use crate::stats::{Direction, MoQStatsEvent};
use crate::track::TrackNamespace;
use crate::transport::{SendPriority, StreamId, TransportAction, TransportInput, TransportType};
use crate::{Command, Error, Event, MoQSession, RequestId, Role, Timed, TrackData, Version};

use ControlMessage as Message;
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

fn goaway(uri: &str, timeout: Option<Duration>) -> Goaway {
    Goaway {
        new_session_uri: uri.into(),
        timeout,
    }
}

/// As the peer of `receiver` sends it.
fn goaway_frame(version: Version, receiver: Role, uri: &str) -> Bytes {
    let request_id = (version == Draft18).then_some(index(receiver) as u64);
    let goaway = goaway(uri, None);
    encoded(version, Frame::Goaway { goaway, request_id })
}

// ---------------------------------------------------------------------------
// Setup

#[rstest]
fn two_sessions_connect_in_every_order(#[values(Draft18, Draft22)] version: Version) {
    let orders = for_every_order(|choices| {
        let mut pair = Pair::new(version, Options::default());
        // Requests and data that are faster than the SETUP of their side.
        let requests = ROLES.map(|role| {
            let request = refused_request(version, index(role) as u64);
            pair.open_raw(role, true, &request, false)
        });
        pair.open_raw(Role::Client, false, &subgroup(), true);
        pair.run(choices);
        for (role, request) in ROLES.into_iter().zip(requests) {
            let end = pair.end(role);
            assert!(matches!(end.events[..], [Event::Setup(_)]), "{end:?}");
            assert_eq!(end.close, None);
            assert_eq!(
                pair.unread(request, other(role)),
                (vec![], true),
                "no answer"
            );
        }
        // Nobody will ever tell the server what the data was for.
        assert_eq!(pair.end(Role::Client).session.poll_timeout(), None);
        pair.wait(MoQSettings::default().unknown_alias_timeout);
        assert_eq!(pair.end(Role::Server).session.poll_timeout(), None);
        pair.assert_clean();
    });
    assert!(orders > 100, "{orders}");
}

#[rstest]
fn the_size_of_the_pieces_does_not_matter(#[values(Draft18, Draft22)] version: Version) {
    for seed in 0..200 {
        let mut pair = Pair::new(version, Options::default());
        pair.split = 1 + (seed % 5) as usize;
        for role in ROLES {
            let request = refused_request(version, index(role) as u64);
            pair.open_raw(role, true, &request, true);
            pair.open_raw(role, false, &subgroup(), true);
        }
        pair.run(&mut Choices::random(seed * 7919 + 1));
        for end in &pair.ends {
            assert!(matches!(end.events[..], [Event::Setup(_)]));
            assert_eq!(end.close, None);
        }
    }
}

#[rstest]
fn setup_waits_for_credit(#[values(Draft18, Draft22)] version: Version) {
    let options = Options {
        uni_credit: [0, 3],
        ..Options::default()
    };
    let mut pair = Pair::new(version, options);
    let request = pair.open_raw(Role::Server, true, &refused_request(version, 1), false);
    pair.input(
        Role::Client,
        TransportInput::UniStreamCredit { additional: 0 },
    );
    pair.run(&mut Choices::default());
    // The client knows the server's options, but cannot answer yet.
    assert!(matches!(
        pair.end(Role::Client).events[..],
        [Event::Setup(_)]
    ));
    assert_eq!(pair.end(Role::Server).events, []);
    assert!(!pair.unread(request, Role::Client).1);

    pair.give_credit(Role::Client, 1);
    pair.run(&mut Choices::default());
    assert!(matches!(
        pair.end(Role::Server).events[..],
        [Event::Setup(_)]
    ));
    assert!(pair.unread(request, Role::Client).1);
}

#[rstest]
fn the_control_stream_comes_first_with_our_setup(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Role::Client, Role::Server)] role: Role,
) {
    let solo = Solo::new(version, role);
    let stream_id = StreamId::Local(0);
    let create = TransportAction::CreateUniStream {
        stream_id,
        priority: SendPriority::Control,
    };
    assert_eq!(solo.actions[0], create);
    let frames = solo.sent_frames(stream_id, StreamContext::None);
    let [Frame::Setup(setup)] = &frames[..] else {
        panic!("{frames:?}");
    };
    let implementation = setup.moqt_implementation.as_deref().unwrap();
    assert!(implementation.starts_with("moqp/"), "{implementation}");
    // Draft 18 does not have the option, so the codec leaves it out.
    let updates = (version == Draft22).then_some(DEFAULT_MAX_REQUEST_UPDATES);
    assert_eq!(setup.max_request_updates, updates);
    assert_eq!(setup.max_auth_token_cache_size, None);
    let ranges = (version == Draft22).then_some(DEFAULT_MAX_FILTER_RANGES);
    assert_eq!(setup.max_filter_ranges, ranges);
}

#[test]
fn options_that_we_cannot_send_are_refused() {
    let new = |role, transport_type, setup| {
        let settings = MoQSettings::default();
        Solo::with(Draft22, role, transport_type, setup, settings).map(|solo| {
            let mut frames = solo.sent_frames(StreamId::Local(0), StreamContext::None);
            match frames.pop() {
                Some(Frame::Setup(setup)) => setup,
                frame => panic!("{frame:?}"),
            }
        })
    };
    let with = |change: fn(&mut Setup)| {
        let mut setup = Setup::default();
        change(&mut setup);
        setup
    };
    let quic = TransportType::Quic;
    let path = || with(|setup| setup.path = Some("/a?b".into()));
    let authority = || with(|setup| setup.authority = Some("a.example:443".into()));
    for setup in [path(), authority()] {
        assert!(new(Role::Client, quic, setup.clone()).is_ok());
        assert!(new(Role::Server, quic, setup.clone()).is_err());
        assert!(new(Role::Client, TransportType::WebTransport, setup).is_err());
    }
    let bad: [fn(&mut Setup); 5] = [
        |setup| setup.path = Some("a".into()),
        |setup| setup.authority = Some("a b".into()),
        |setup| setup.max_request_updates = Some(0),
        |setup| setup.max_auth_token_cache_size = Some(1),
        |setup| setup.auth_tokens = vec![AuthToken::UseAlias { alias: 1 }],
    ];
    for change in bad {
        assert!(new(Role::Client, quic, with(change)).is_err());
    }
    let sent = new(
        Role::Client,
        quic,
        with(|setup| {
            setup.moqt_implementation = Some(String::new());
            setup.max_request_updates = Some(3);
            setup.max_filter_ranges = Some(0);
        }),
    );
    let sent = sent.unwrap();
    assert_eq!(sent.moqt_implementation, None);
    assert_eq!(sent.max_request_updates, Some(3));
    assert_eq!(sent.max_filter_ranges, Some(0));
}

#[rstest]
fn path_and_authority_come_only_from_a_quic_client(#[values(Draft18, Draft22)] version: Version) {
    use TransportType::{Quic, WebTransport};
    let receive = |role, transport_type, peer_setup: &Setup| {
        let settings = MoQSettings::default();
        let mut solo =
            Solo::with(version, role, transport_type, Setup::default(), settings).unwrap();
        solo.uni(CONTROL, &setup(version, peer_setup.clone()), false);
        solo
    };
    let path = |path: &str| Setup {
        path: Some(path.into()),
        ..Setup::default()
    };
    let authority = |authority: &str| Setup {
        authority: Some(authority.into()),
        ..Setup::default()
    };
    for good in [path("/a?b"), path(""), authority("a.example")] {
        let solo = receive(Role::Server, Quic, &good);
        solo.assert_open();
        assert_eq!(solo.end.events, [Event::Setup(good)]);
    }
    for (bad, not_allowed, malformed) in [
        (path("a"), Code::INVALID_PATH, Code::MALFORMED_PATH),
        (
            authority(""),
            Code::INVALID_AUTHORITY,
            Code::MALFORMED_AUTHORITY,
        ),
    ] {
        let code = |role, transport_type| receive(role, transport_type, &bad).closed_with();
        assert_eq!(code(Role::Server, Quic), malformed);
        assert_eq!(code(Role::Server, WebTransport), not_allowed);
        assert_eq!(code(Role::Client, Quic), not_allowed);
    }
}

#[rstest]
#[case("a.example", true)]
#[case("a.example:4433", true)]
#[case("a.example:", true)]
#[case("user:pass@a.example:1", true)]
#[case("%41.example", true)]
#[case("192.0.2.1:1", true)]
#[case("[2001:db8::1]", true)]
#[case("[2001:db8::1]:443", true)]
#[case("[v1.a:b]:1", true)]
#[case("", false)]
#[case(":443", false)]
#[case("user@", false)]
#[case("a b", false)]
#[case("a.example:4x", false)]
#[case("a:1:2", false)]
#[case("a@b@c", false)]
#[case("%4.example", false)]
#[case("%4", false)]
#[case("a/b", false)]
#[case("[2001:db8::1", false)]
#[case("[2001:db8::1]443", false)]
#[case("[a]", false)]
#[case("[]", false)]
#[case("[v.a]", false)]
#[case("[v1.]", false)]
#[case("é", false)]
fn authorities(#[case] text: &str, #[case] valid: bool) {
    assert_eq!(is_authority(text), valid, "{text}");
}

#[rstest]
#[case("", true)]
#[case("/", true)]
#[case("/a//b:@!$&'()*+,;=-._~", true)]
#[case("/a%2Fb?c=d/e?f", true)]
#[case("?query", true)]
#[case("a", false)]
#[case("/a b", false)]
#[case("/a#b", false)]
#[case("/a?b#c", false)]
#[case("/%zz", false)]
#[case("/%2", false)]
#[case("/é", false)]
fn paths(#[case] text: &str, #[case] valid: bool) {
    assert_eq!(is_path(text), valid, "{text}");
}

#[rstest]
fn tokens_in_setup(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Role::Client, Role::Server)] role: Role,
) {
    let receive = |token| {
        let mut solo = Solo::new(version, role);
        let auth_tokens = vec![token];
        let peer_setup = Setup {
            auth_tokens,
            ..Setup::default()
        };
        solo.uni(CONTROL, &setup(version, peer_setup), false);
        solo
    };
    let by_value = AuthToken::UseValue {
        token_type: 1,
        token_value: Bytes::from_static(b"secret"),
    };
    let register = AuthToken::Register {
        alias: 5,
        token_type: 1,
        token_value: Bytes::from_static(b"secret"),
    };
    // We have no room to register it, so it counts as sent by value.
    for token in [by_value.clone(), register] {
        let solo = receive(token);
        solo.assert_open();
        let [Event::Setup(setup)] = &solo.end.events[..] else {
            panic!("{:?}", solo.end.events);
        };
        assert_eq!(setup.auth_tokens, std::slice::from_ref(&by_value));
    }
    for token in [
        AuthToken::Delete { alias: 5 },
        AuthToken::UseAlias { alias: 5 },
    ] {
        assert_eq!(receive(token).closed_with(), Code::PROTOCOL_VIOLATION);
    }
}

#[rstest]
fn early_streams_wait_for_the_setup(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::new(version, Role::Server);
    solo.actions.clear();
    solo.bidi(StreamId::Peer(1), &refused_request(version, 0), false);
    solo.uni(StreamId::Peer(2), &subgroup(), false);
    // Not even a mistake is looked at.
    solo.bidi(StreamId::Peer(3), &refused_request(version, 2)[..5], false);
    assert_eq!(solo.actions, []);
    assert_eq!(solo.end.events, []);

    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    let code = solo.refused_with(StreamId::Peer(1), FrameType::SubscribeNamespace);
    assert_eq!(code, RequestErrorCode::DOES_NOT_EXIST);
    let stop = TransportAction::StopSending {
        stream_id: StreamId::Peer(2),
        code: ResetStreamErrorCode::CANCELLED,
    };
    // It may belong to a request that is still on its way.
    assert!(!solo.actions.contains(&stop));
    solo.wait(MoQSettings::default().unknown_alias_timeout);
    assert!(solo.actions.contains(&stop));
    assert!(!solo.written(StreamId::Peer(3)).1);
    solo.data(StreamId::Peer(3), &refused_request(version, 2)[5..], false);
    solo.refused_with(StreamId::Peer(3), FrameType::SubscribeNamespace);
    solo.assert_open();

    // A stream that has ended needs no STOP_SENDING.
    let mut solo = Solo::new(version, Role::Server);
    solo.actions.clear();
    solo.uni(StreamId::Peer(1), &subgroup(), false);
    solo.data(StreamId::Peer(1), &[], true);
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.wait(MoQSettings::default().unknown_alias_timeout);
    assert_eq!(solo.actions, []);
    assert_eq!(solo.end.session.leftovers(), []);
}

#[rstest]
fn early_streams_have_a_limit(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::new(version, Role::Server);
    solo.actions.clear();
    let count = MAX_EARLY_STREAMS as u64;
    for id in 1..=count {
        solo.bidi(StreamId::Peer(id), &[], false);
    }
    assert_eq!(solo.actions, []);
    let code = ResetStreamErrorCode::EXCESSIVE_LOAD;
    let stream_id = StreamId::Peer(count + 1);
    solo.bidi(stream_id, &[], false);
    let refused = [
        TransportAction::ResetStream { stream_id, code },
        TransportAction::StopSending { stream_id, code },
    ];
    assert_eq!(std::mem::take(&mut solo.actions), refused);
    let stream_id = StreamId::Peer(count + 2);
    solo.uni(stream_id, &subgroup(), false);
    let refused = [TransportAction::StopSending { stream_id, code }];
    assert_eq!(std::mem::take(&mut solo.actions), refused);

    // One that the peer gives up makes room.
    solo.input(TransportInput::ResetStream {
        stream_id: StreamId::Peer(1),
        code,
    });
    solo.actions.clear();
    solo.bidi(StreamId::Peer(count + 3), &[], false);
    assert_eq!(solo.actions, []);
    // The control stream always gets through.
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    assert!(matches!(solo.end.events[..], [Event::Setup(_)]));
    solo.assert_open();
}

#[rstest]
fn early_streams_do_not_fill_the_memory(#[values(Draft18, Draft22)] version: Version) {
    let settings = MoQSettings::default().with_buffering_thresholds(
        BufferingThresholds::default()
            .with_per_stream_receive(100)
            .with_per_session_receive(250),
    );
    let mut solo = Solo::with(
        version,
        Role::Server,
        TransportType::Quic,
        Setup::default(),
        settings,
    )
    .unwrap();
    solo.actions.clear();
    // Without the header, which is read at once, it holds 90 bytes.
    let mut data = subgroup().to_vec();
    data.resize(95, 0);
    let readable = |id, enabled| TransportAction::SetReadable {
        stream_id: StreamId::Peer(id),
        enabled,
    };
    solo.uni(StreamId::Peer(1), &data, false);
    assert_eq!(solo.actions, []);
    solo.data(StreamId::Peer(1), &[0; 10], false);
    assert_eq!(std::mem::take(&mut solo.actions), [readable(1, false)]);
    solo.bidi(StreamId::Peer(2), &refused_request(version, 0), false);
    solo.uni(StreamId::Peer(3), &data, false);
    assert_eq!(solo.actions, []);
    // All together are over the limit now, so this one has to wait at once.
    solo.bidi(StreamId::Peer(4), &data, false);
    assert_eq!(std::mem::take(&mut solo.actions), [readable(4, false)]);
    solo.input(TransportInput::ResetStream {
        stream_id: StreamId::Peer(4),
        code: ResetStreamErrorCode::CANCELLED,
    });
    solo.actions.clear();
    solo.data(StreamId::Peer(2), &[0; 1], false);
    assert_eq!(solo.actions, [], "there is room again");
    solo.data(StreamId::Peer(2), &[0; 80], false);
    assert_eq!(solo.actions.last(), Some(&readable(2, false)));
    solo.actions.clear();

    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.refused_with(StreamId::Peer(2), FrameType::SubscribeNamespace);
    // Its stream is read to the end. The other has to wait again, now because
    // nobody knows what it is for.
    assert!(solo.actions.contains(&readable(2, true)));
    let is_first = |action: &&TransportAction| {
        matches!(
            action,
            TransportAction::SetReadable {
                stream_id: StreamId::Peer(1),
                ..
            }
        )
    };
    let of_first: Vec<_> = solo.actions.iter().filter(is_first).cloned().collect();
    assert_eq!(of_first, [readable(1, true), readable(1, false)]);
    solo.assert_open();
}

#[rstest]
fn setup_timeout(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] peer_is_silent: bool,
) {
    let settings = MoQSettings::default();
    let options = Options {
        // Without credit it is our own SETUP that is missing.
        uni_credit: if peer_is_silent { [1, 0] } else { [0, 1] },
        ..Options::default()
    };
    let mut pair = Pair::new(version, options);
    pair.run(&mut Choices::default());
    let started = pair.now;
    let session = &mut pair.end(Role::Client).session;
    assert_eq!(
        session.poll_timeout(),
        Some(started + settings.setup_timeout)
    );
    pair.wait(settings.setup_timeout - Duration::from_millis(1));
    assert_eq!(pair.end(Role::Client).close, None);
    pair.wait(Duration::from_millis(1));
    let end = pair.end(Role::Client);
    assert_eq!(end.closed(), Some((Code::CONTROL_MESSAGE_TIMEOUT, false)));
    assert_eq!(end.session.poll_timeout(), None);
}

#[rstest]
fn setup_comes_once(#[values(Draft18, Draft22)] version: Version) {
    let again = setup(version, Setup::default());
    let mut solo = Solo::connected(version, Role::Server);
    solo.data(CONTROL, &again, false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);

    let mut solo = Solo::connected(version, Role::Server);
    solo.uni(StreamId::Peer(1), &again, false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);

    // Two streams of that type are one too many, before any SETUP is complete.
    let mut solo = Solo::new(version, Role::Server);
    solo.uni(CONTROL, &again[..2], false);
    solo.assert_open();
    solo.uni(StreamId::Peer(1), &again[..2], false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

// ---------------------------------------------------------------------------
// Streams

#[rstest]
fn control_streams_stay_open(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Role::Client, Role::Server)] role: Role,
) {
    let code = ResetStreamErrorCode::CANCELLED;
    let ends: [fn(&mut Solo); 3] = [
        |solo| solo.data(CONTROL, &[], true),
        |solo| {
            solo.input(TransportInput::ResetStream {
                stream_id: CONTROL,
                code: ResetStreamErrorCode::CANCELLED,
            });
        },
        |solo| {
            solo.input(TransportInput::StopSending {
                stream_id: StreamId::Local(0),
                code: ResetStreamErrorCode::CANCELLED,
            });
        },
    ];
    let moment = Duration::from_millis(1);
    for end in ends {
        // It is a violation if the session goes on. The first end counts.
        let mut solo = Solo::connected(version, role);
        end(&mut solo);
        solo.wait(END_AFTER_CONTROL_STREAM - moment);
        ends[2](&mut solo);
        solo.assert_open();
        solo.wait(moment);
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);

        // But a peer that closes a session of WebTransport ends all its streams first.
        let mut solo = Solo::connected(version, role);
        end(&mut solo);
        let code = Some(Code::NO_ERROR);
        solo.input(TransportInput::SessionEnd { code });
        assert_eq!(solo.end.closed(), Some((Code::NO_ERROR, true)));
        assert_eq!(solo.end.session.poll_timeout(), None);
    }
    // Before its type has arrived, it is no control stream.
    let mut solo = Solo::new(version, role);
    solo.uni(StreamId::Peer(9), &hex("80"), false);
    solo.input(TransportInput::ResetStream {
        stream_id: StreamId::Peer(9),
        code,
    });
    solo.assert_open();
}

#[rstest]
fn unknown_stream_types_close_the_session(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] after_setup: bool,
) {
    for data in [varint(0x07), varint(0x9D), varint(0x7F * 5 + 0x9D)] {
        let mut solo = if after_setup {
            Solo::connected(version, Role::Client)
        } else {
            Solo::new(version, Role::Client)
        };
        solo.uni(StreamId::Peer(3), &data, false);
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
    }
    let mut solo = Solo::connected(version, Role::Client);
    solo.uni(StreamId::Peer(3), &[], true);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

#[rstest]
fn request_streams_start_with_a_request(#[values(Draft18, Draft22)] version: Version) {
    let role = Role::Server;
    let not_requests = [
        setup(version, Setup::default()),
        goaway_frame(version, role, ""),
        // REQUEST_OK, and a type that does not exist.
        hex("07 0001 00"),
        hex("3F 0000"),
    ];
    for data in not_requests {
        let mut solo = Solo::connected(version, role);
        solo.bidi(StreamId::Peer(1), &data, false);
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION, "{data:x?}");
    }
    for len in [0, 1, 6] {
        let mut solo = Solo::connected(version, role);
        solo.bidi(StreamId::Peer(1), &refused_request(version, 0)[..len], true);
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
    }
}

#[rstest]
fn only_goaway_follows_setup_on_the_control_stream(#[values(Draft18, Draft22)] version: Version) {
    for data in [
        refused_request(version, 0),
        hex("07 0001 00"),
        hex("3F 0000"),
    ] {
        let mut solo = Solo::connected(version, Role::Server);
        solo.data(CONTROL, &data, false);
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
    }
}

/// Nothing may have the name `.`, and we have no session-level tracks (2.4.3, 6.5).
fn reserved_requests(version: Version, first_id: u64) -> Vec<(FrameType, Bytes)> {
    let namespace = || TrackNamespace::new([".session", "a"]);
    let frames = [
        Frame::PublishNamespace {
            request_id: first_id,
            publish_namespace: PublishNamespace::new(namespace()),
        },
        Frame::SubscribeNamespace {
            request_id: first_id + 2,
            subscribe_namespace: SubscribeNamespace::new(namespace()),
        },
        Frame::SubscribeTracks {
            request_id: first_id + 4,
            subscribe_tracks: SubscribeTracks::new(namespace()),
        },
    ];
    frames
        .into_iter()
        .map(|frame| (frame.request().unwrap().0, encoded(version, frame)))
        .collect()
}

#[rstest]
fn reserved_namespaces_are_refused(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Role::Client, Role::Server)] role: Role,
) {
    let settings = MoQSettings::default().with_events(EventSettings::default().with_stats(true));
    let transport_type = TransportType::Quic;
    let mut solo = Solo::with(version, role, transport_type, Setup::default(), settings).unwrap();
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    let requests = reserved_requests(version, peer_id(role));
    assert_eq!(requests.len(), 3);
    for (stream, (request, data)) in (1..).zip(&requests) {
        let stream_id = StreamId::Peer(stream);
        solo.bidi(stream_id, data, false);
        let code = solo.refused_with(stream_id, *request);
        assert_eq!(code, RequestErrorCode::DOES_NOT_EXIST);
        // What follows is thrown away, and the peer may end it as it likes.
        solo.data(stream_id, b"anything", stream % 2 == 0);
        solo.input(TransportInput::StopSending {
            stream_id,
            code: ResetStreamErrorCode::CANCELLED,
        });
    }
    solo.assert_open();
    use MoQStatsEvent as Stats;
    let code = RequestErrorCode::DOES_NOT_EXIST;
    let publisher = |id, event| Event::PublisherStats {
        request_id: RequestId::Peer(id),
        event,
    };
    let subscriber = |id, event| Event::SubscriberStats {
        request_id: RequestId::Peer(id),
        event,
    };
    let stats = [
        subscriber(0, Stats::PublishNamespaceError(code)),
        publisher(1, Stats::SubscribeNamespaceError(code)),
        publisher(2, Stats::SubscribeTracksError(code)),
    ];
    assert_eq!(solo.end.optional, stats);

    let mut solo = Solo::connected(version, role);
    solo.bidi(
        StreamId::Peer(1),
        &refused_request(version, 1 - peer_id(role)),
        false,
    );
    assert_eq!(solo.closed_with(), Code::INVALID_REQUEST_ID);
}

#[rstest]
fn a_request_can_be_cancelled_while_it_arrives(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] by_reset: bool,
) {
    let stream_id = StreamId::Peer(1);
    let code = ResetStreamErrorCode::CANCELLED;
    let mut solo = Solo::connected(version, Role::Server);
    solo.bidi(stream_id, &refused_request(version, 0)[..4], false);
    if by_reset {
        solo.input(TransportInput::ResetStream { stream_id, code });
        let ours = [TransportAction::ResetStream { stream_id, code }];
        assert_eq!(solo.actions, ours);
    } else {
        solo.input(TransportInput::StopSending { stream_id, code });
        let both = [
            TransportAction::ResetStream { stream_id, code },
            TransportAction::StopSending { stream_id, code },
        ];
        assert_eq!(solo.actions, both);
    }
    solo.data(stream_id, b"late", true);
    solo.assert_open();
}

#[rstest]
fn padding_is_discarded(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] after_setup: bool,
) {
    let mut solo = if after_setup {
        Solo::connected(version, Role::Client)
    } else {
        Solo::new(version, Role::Client)
    };
    solo.actions.clear();
    let mut padding = BytesMut::new();
    write_padding_stream(&mut padding, 100);
    let stream_id = StreamId::Peer(5);
    // As many as the peer likes, and it may cancel them at any time.
    for id in 5..5 + 2 * MAX_EARLY_STREAMS as u64 {
        solo.uni(StreamId::Peer(id), &padding, id % 3 == 0);
    }
    for _ in 0..100 {
        solo.data(stream_id, &[0; 10_000], false);
    }
    solo.input(TransportInput::ResetStream {
        stream_id,
        code: ResetStreamErrorCode::CANCELLED,
    });
    solo.input(TransportInput::Datagram(hex("F0 132B3E29 0000")));
    solo.assert_open();
    assert_eq!(solo.actions, []);
}

#[rstest]
fn bad_datagrams_close_the_session(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Role::Client);
    // An object of a track that we do not know: it may be late.
    solo.input(TransportInput::Datagram(hex("00 07 00 00 80 'a")));
    solo.assert_open();
    solo.input(TransportInput::Datagram(hex("3F 00")));
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

// ---------------------------------------------------------------------------
// GOAWAY and draining

#[rstest]
fn sessions_drain_in_every_order(#[values(Draft18, Draft22)] version: Version) {
    let orders = for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        let uri = "moqt://b.example/";
        let command = Command::Goaway(goaway(uri, Some(10 * ONE_SECOND)));
        pair.command(Role::Server, command).unwrap();
        // A request that is under way at the same time still gets its answer.
        pair.open_raw(Role::Client, true, &refused_request(version, 0), true);
        // The client leaves when it has seen the GOAWAY.
        let mut leaving = false;
        while pair.step(choices) {
            let end = pair.end(Role::Client);
            if !leaving && matches!(end.events.last(), Some(Event::Goaway(_))) {
                leaving = true;
                pair.command(Role::Client, Command::Drain).unwrap();
            }
        }
        let client = &pair.ends[0];
        let goaway = Event::Goaway(goaway(uri, Some(10 * ONE_SECOND)));
        assert_eq!(client.events[0], goaway);
        assert_eq!(client.closed(), Some((Code::NO_ERROR, false)));
        assert_eq!(pair.ends[1].closed(), Some((Code::NO_ERROR, true)));
        assert_eq!(pair.ends.each_ref().map(|end| end.events.len()), [2, 1]);
    });
    assert!(orders > 5, "{orders}");
}

#[rstest]
fn the_last_answer_arrives_before_the_session_closes(#[values(Draft18, Draft22)] version: Version) {
    for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        let request = refused_request(version, 0);
        let id = pair.open_raw(Role::Client, true, &request[..4], false);
        while pair.step(choices) {}
        // It is still arriving, so there is something to wait for.
        pair.command(Role::Server, Command::Drain).unwrap();
        assert_eq!(pair.end(Role::Server).close, None);
        pair.write_raw(id, Role::Client, &request[4..], true);
        let mut answered = false;
        while pair.step(choices) {
            if pair.end(Role::Server).close.is_none() {
                answered |= pair.unread(id, Role::Server) == (vec![], true);
            }
        }
        assert!(answered);
        assert_eq!(
            pair.end(Role::Server).closed(),
            Some((Code::NO_ERROR, false))
        );
        assert_eq!(
            pair.end(Role::Client).closed(),
            Some((Code::NO_ERROR, true))
        );
    });
}

#[rstest]
fn draining_with_nothing_open_closes_at_once(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    pair.command(Role::Client, Command::Drain).unwrap();
    assert_eq!(
        pair.end(Role::Client).closed(),
        Some((Code::NO_ERROR, false))
    );
}

#[rstest]
fn drain_flush_timeout(#[values(Draft18, Draft22)] version: Version) {
    let timeout = MoQSettings::default().drain_flush_timeout;
    let mut pair = Pair::connected(version, Options::default());
    pair.hold_acknowledgements = true;
    pair.open_raw(Role::Client, true, &refused_request(version, 0), true);
    pair.run(&mut Choices::default());
    pair.command(Role::Server, Command::Drain).unwrap();
    let end = pair.end(Role::Server);
    assert_eq!(end.close, None, "the answer may be lost");
    let at = end.session.poll_timeout();
    assert_eq!(at, Some(pair.now + timeout));

    // More requests do not keep it open for longer. They are refused.
    pair.wait(timeout / 2);
    let id = pair.open_raw(Role::Client, true, &refused_request(version, 2), true);
    pair.open_raw(Role::Client, true, &refused_request(version, 4)[..3], false);
    pair.run(&mut Choices::default());
    assert!(pair.unread(id, Role::Server).1);
    assert_eq!(pair.end(Role::Server).session.poll_timeout(), at);
    pair.wait(timeout / 2);
    assert_eq!(
        pair.end(Role::Server).closed(),
        Some((Code::NO_ERROR, false))
    );
}

#[rstest]
fn an_answer_that_nobody_wants_does_not_hold_up_the_end(
    #[values(Draft18, Draft22)] version: Version,
) {
    let stream_id = StreamId::Peer(1);
    let mut solo = Solo::connected(version, Role::Server);
    solo.bidi(stream_id, &refused_request(version, 0), true);
    solo.command(Command::Drain).unwrap();
    solo.assert_open();
    solo.input(TransportInput::StopSending {
        stream_id,
        code: ResetStreamErrorCode::CANCELLED,
    });
    assert_eq!(solo.closed_with(), Code::NO_ERROR);
}

#[rstest]
fn a_draining_session_refuses_requests(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Role::Server);
    solo.bidi(StreamId::Peer(1), &refused_request(version, 0)[..3], false);
    solo.command(Command::Drain).unwrap();
    solo.bidi(StreamId::Peer(2), &refused_request(version, 2), true);
    let code = solo.refused_with(StreamId::Peer(2), FrameType::SubscribeNamespace);
    assert_eq!(code, RequestErrorCode::GOING_AWAY);
    let request = ControlMessage::TrackStatus(TrackStatus::default());
    let command = Command::Control {
        request_id: RequestId::Local(0),
        message: request,
    };
    assert_eq!(solo.command(command), Err(Error::Draining));
    solo.assert_open();
}

#[rstest]
fn goaway_timeout(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Role::Server);
    solo.bidi(StreamId::Peer(1), &refused_request(version, 0)[..3], false);
    let timeout = 3 * ONE_SECOND;
    solo.command(Command::Goaway(goaway("", Some(timeout))))
        .unwrap();
    assert_eq!(
        solo.end.session.poll_timeout(),
        Some(solo.now + timeout),
        "a request is open"
    );
    solo.wait(timeout - Duration::from_millis(1));
    solo.assert_open();
    solo.wait(Duration::from_millis(1));
    assert_eq!(solo.closed_with(), Code::GOAWAY_TIMEOUT);

    // With nothing open, nobody was too slow.
    let mut solo = Solo::connected(version, Role::Server);
    let short = Duration::from_millis(10);
    solo.command(Command::Goaway(goaway("", Some(short))))
        .unwrap();
    solo.wait(short);
    assert_eq!(solo.closed_with(), Code::NO_ERROR);

    // Without a timeout only the requests count.
    for timeout in [None, Some(Duration::ZERO), Some(Duration::MAX)] {
        let mut solo = Solo::connected(version, Role::Server);
        solo.bidi(StreamId::Peer(1), &refused_request(version, 0)[..3], false);
        let before = solo.end.session.poll_timeout();
        solo.command(Command::Goaway(goaway("", timeout))).unwrap();
        assert_eq!(solo.end.session.poll_timeout(), before);
    }
}

#[rstest]
fn goaway_names_the_first_request_that_is_too_late(
    #[values(Role::Client, Role::Server)] role: Role,
) {
    let sent = |version, requests: &[u64]| {
        let mut solo = Solo::connected(version, role);
        for (stream, request_id) in (1..).zip(requests) {
            let data = refused_request(version, *request_id);
            solo.bidi(StreamId::Peer(stream), &data, true);
        }
        solo.command(Command::Goaway(Goaway::default())).unwrap();
        let frames = solo.sent_frames(StreamId::Local(0), StreamContext::None);
        match &frames[..] {
            [Frame::Goaway { request_id, .. }] => *request_id,
            frames => panic!("{frames:?}"),
        }
    };
    let first = peer_id(role);
    assert_eq!(sent(Draft18, &[]), Some(first));
    assert_eq!(sent(Draft18, &[first + 4, first]), Some(first + 6));
    assert_eq!(sent(Draft22, &[first]), None);
}

#[rstest]
fn goaway_may_follow_setup_at_once(
    #[values(Draft18, Draft22)] version: Version,
    #[values(1, 2, 1000)] split: usize,
) {
    // Before we had credit for our own control stream, too.
    let now = Instant::now();
    let session = MoQSession::new(
        now,
        version,
        Role::Client,
        TransportType::Quic,
        Setup::default(),
        MoQSettings::default(),
    );
    let mut end = Endpoint::new(session.unwrap(), now);
    let command = Command::Goaway(goaway("", None));
    end.session.handle_event(Timed::new(now, command)).unwrap();
    assert_eq!(end.poll(now), []);
    end.uni_credit = 1;
    let credit = TransportInput::UniStreamCredit { additional: 1 };
    end.session.handle_read(Timed::new(now, credit)).unwrap();
    let mut data = BytesMut::new();
    for action in end.poll(now) {
        if let TransportAction::WriteStreamData { data: more, .. } = action {
            data.put_slice(&more);
        }
    }

    let mut solo = Solo::new(version, Role::Server);
    solo.input(TransportInput::NewUniStream { stream_id: CONTROL });
    for piece in data.chunks(split) {
        solo.data(CONTROL, piece, false);
    }
    solo.assert_open();
    assert!(matches!(
        solo.end.events[..],
        [Event::Setup(_), Event::Goaway(_)]
    ));
}

#[rstest]
fn goaway_with_mistakes(#[values(Draft18, Draft22)] version: Version) {
    let receive = |role, messages: &[Bytes]| {
        let mut solo = Solo::connected(version, role);
        for message in messages {
            solo.data(CONTROL, message, false);
        }
        solo
    };
    let uri = "moqt://b.example";
    let plain = |role| goaway_frame(version, role, "");
    receive(Role::Client, &[goaway_frame(version, Role::Client, uri)]).assert_open();
    let with_uri = goaway_frame(version, Role::Server, uri);
    let code = receive(Role::Server, &[with_uri]).closed_with();
    assert_eq!(code, Code::PROTOCOL_VIOLATION);
    for role in ROLES {
        let code = receive(role, &[plain(role), plain(role)]).closed_with();
        assert_eq!(code, Code::PROTOCOL_VIOLATION);
        // A Request ID that we could never have used.
        if version == Draft18 {
            let code = receive(role, &[plain(other(role))]).closed_with();
            assert_eq!(code, Code::INVALID_REQUEST_ID);
        }
    }
}

#[rstest]
fn goaway_that_we_cannot_send(#[values(Draft18, Draft22)] version: Version) {
    let mut client = Solo::connected(version, Role::Client);
    let with_uri = Command::Goaway(goaway("moqt://b.example", None));
    assert!(client.command(with_uri).is_err());
    let mut server = Solo::connected(version, Role::Server);
    let too_long = Command::Goaway(goaway(&"a".repeat(8193), None));
    assert!(server.command(too_long).is_err());
    for solo in [&mut client, &mut server] {
        assert_eq!(solo.actions, []);
        assert_eq!(solo.end.session.poll_timeout(), None);
    }
    let plain = || Command::Goaway(Goaway::default());
    server.command(plain()).unwrap();
    assert!(server.command(plain()).is_err());
    server.assert_open();
}

#[rstest]
fn after_a_goaway_we_make_no_requests(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Role::Client, Role::Server)] role: Role,
) {
    let mut solo = Solo::connected(version, role);
    solo.data(CONTROL, &goaway_frame(version, role, ""), false);
    let id = RequestId::Local(0);
    let result = solo.control(id, Message::Subscribe(SubscribeRequest::new(track("a"))));
    assert_eq!(result, Err(Error::Draining));
    let result = solo.control(id, Message::Publish(PublishRequest::new(track("a"))));
    assert_eq!(result, Err(Error::Draining));
    assert_eq!(solo.actions, []);
    solo.assert_open();
}

// ---------------------------------------------------------------------------
// Closing

#[rstest]
fn closing(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::new(version, Role::Server);
    solo.end.session.close(solo.now).unwrap();
    solo.end.session.close(solo.now).unwrap();
    solo.actions.extend(solo.end.poll(solo.now));
    assert_eq!(solo.closed_with(), Code::NO_ERROR);
    // Our SETUP was written before, so it goes first.
    assert_eq!(solo.actions.len(), 3);
    assert!(matches!(
        solo.actions[2],
        TransportAction::CloseSession { .. }
    ));

    // `Endpoint::poll` checks that nothing more comes out.
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.input(TransportInput::SessionEnd { code: None });
    solo.wait(100 * ONE_SECOND);
    assert_eq!(solo.command(Command::Drain), Err(Error::Closed));
    let request_id = RequestId::Local(0);
    let data = TrackData::new(
        request_id,
        TrackItem::EndOfFetch {
            data_stream_id: DataStreamId(0),
        },
    );
    let data = Timed::new(solo.now, data);
    assert_eq!(solo.end.session.handle_write(data), Err(Error::Closed));
}

#[rstest]
fn the_application_can_close_with_a_reason(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::new(version, Options::default());
    pair.run(&mut Choices::default());
    let code = Code::INVALID_PATH;
    let reason = "no such path".to_owned();
    let command = Command::Close {
        code,
        reason: reason.clone(),
    };
    pair.command(Role::Server, command).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Role::Server).close, Some((code, reason)));
    assert_eq!(pair.end(Role::Server).closed(), Some((code, false)));
    assert_eq!(pair.end(Role::Client).closed(), Some((code, true)));
}

#[rstest]
fn a_lost_connection_ends_the_session(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Role::Client);
    solo.command(Command::Goaway(goaway("", Some(ONE_SECOND))))
        .unwrap();
    solo.actions.clear();
    solo.input(TransportInput::SessionEnd { code: None });
    assert_eq!(solo.end.closed(), Some((Code::INTERNAL_ERROR, false)));
    assert_eq!(solo.end.session.poll_timeout(), None);

    // What still waits cannot be carried out any more.
    let mut solo = Solo::connected(version, Role::Client);
    let command = Command::Goaway(Goaway::default());
    let session = &mut solo.end.session;
    session.handle_event(Timed::new(solo.now, command)).unwrap();
    solo.input(TransportInput::SessionEnd { code: None });
    assert_eq!(solo.actions, []);
}

#[test]
fn an_old_time_does_not_turn_the_clock_back() {
    let mut solo = Solo::connected(Draft22, Role::Server);
    let old = solo.now;
    solo.wait(10 * ONE_SECOND);
    let command = Command::Goaway(goaway("", Some(ONE_SECOND)));
    let session = &mut solo.end.session;
    session.handle_event(Timed::new(old, command)).unwrap();
    session.handle_timeout(old + 5 * ONE_SECOND).unwrap();
    let credit = TransportInput::UniStreamCredit { additional: 0 };
    session.handle_read(Timed::new(old, credit)).unwrap();
    assert_eq!(session.poll_timeout(), Some(solo.now + ONE_SECOND));
    assert_eq!(session.poll_write().unwrap().now, solo.now);
    let data = TransportInput::SessionEnd { code: None };
    session.handle_read(Timed::new(old, data)).unwrap();
    let last = std::iter::from_fn(|| session.poll_event()).last();
    assert_eq!(last.unwrap().now, solo.now);
}

// ---------------------------------------------------------------------------
// Optional events

#[rstest]
fn frames_are_reported_if_asked_for(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::default();
    options.settings.events.frames = true;
    let mut pair = Pair::connected(version, options);
    pair.open_raw(Role::Client, true, &refused_request(version, 0), false);
    pair.run(&mut Choices::default());
    let command = Command::Goaway(Goaway::default());
    pair.command(Role::Server, command).unwrap();
    pair.run(&mut Choices::default());

    let frames = |end: &Endpoint| {
        let mut frames = [Vec::new(), Vec::new()];
        for event in &end.optional {
            let Event::Frame {
                direction, message, ..
            } = event
            else {
                panic!("{event:?}");
            };
            frames[usize::from(*direction == Direction::Received)].push(message.clone());
        }
        frames
    };
    let [client_sent, client_received] = frames(&pair.ends[0]);
    let [server_sent, server_received] = frames(&pair.ends[1]);
    assert_eq!(client_sent.len(), 1);
    // The test sent the SUBSCRIBE, not the client.
    assert_eq!(server_received[..1], client_sent);
    assert_eq!(server_received[1..], [refused_request(version, 0)]);
    // SETUP, the refusal, and GOAWAY.
    assert_eq!(server_sent.len(), 3);
    assert_eq!(
        client_received,
        [server_sent[0].clone(), server_sent[2].clone()]
    );

    // By default there are none.
    let pair = Pair::connected(version, Options::default());
    assert!(pair.ends.iter().all(|end| end.optional.is_empty()));
}

#[test]
fn slow_applications_lose_only_optional_events() {
    let settings = MoQSettings::default().with_events(EventSettings::default().with_stats(true));
    let now = Instant::now();
    let mut session = MoQSession::new(
        now,
        Draft22,
        Role::Server,
        TransportType::Quic,
        Setup::default(),
        settings,
    )
    .unwrap();
    let mut input = |input| session.handle_read(Timed::new(now, input)).unwrap();
    input(TransportInput::UniStreamCredit { additional: 1 });
    input(TransportInput::NewUniStream { stream_id: CONTROL });
    input(TransportInput::StreamData {
        stream_id: CONTROL,
        data: setup(Draft22, Setup::default()),
        fin: false,
    });
    let count = MAX_OPTIONAL_EVENTS as u64 + 10;
    for id in 0..count {
        let stream_id = StreamId::Peer(id + 1);
        input(TransportInput::NewBidiStream { stream_id });
        input(TransportInput::StreamData {
            stream_id,
            data: refused_request(Draft22, 2 * id),
            fin: true,
        });
    }
    input(TransportInput::StreamData {
        stream_id: CONTROL,
        data: goaway_frame(Draft22, Role::Server, ""),
        fin: false,
    });
    let events: Vec<_> = std::iter::from_fn(|| session.poll_event())
        .map(|event| event.message)
        .collect();
    assert_eq!(events.len(), MAX_OPTIONAL_EVENTS + 3);
    assert!(matches!(events[0], Event::Setup(_)));
    assert_eq!(events[1], Event::Lost { count: 10 });
    let first = RequestId::Peer(10);
    assert!(matches!(events[2], Event::PublisherStats { request_id, .. } if request_id == first));
    assert!(matches!(events.last(), Some(Event::Goaway(_))));
}

#[test]
fn optional_events_have_a_limit_in_bytes() {
    let mut queue = crate::event_queue::EventQueue::default();
    let now = Instant::now();
    let len = MAX_OPTIONAL_BYTES / 4;
    let frame = |direction| Event::Frame {
        direction,
        stream_id: CONTROL,
        message: Bytes::from(vec![0; len]),
    };
    for _ in 0..2 {
        queue.push_optional(Timed::new(now, frame(Direction::Sent)));
    }
    for _ in 0..4 {
        queue.push_optional(Timed::new(now, frame(Direction::Received)));
    }
    let mut next = || queue.pop().map(|event| event.1.message);
    assert_eq!(next(), Some(Event::Lost { count: 2 }));
    for _ in 0..4 {
        assert_eq!(next(), Some(frame(Direction::Received)));
    }
    assert_eq!(next(), None);
}

// ---------------------------------------------------------------------------
// Anything at all

/// Whatever the peer and the transport do, there is no panic and no `Err`, and
/// `Closed` comes once and last. `Endpoint::poll` checks the order.
#[rstest]
fn random_input_never_breaks_a_session(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Role::Client, Role::Server)] role: Role,
) {
    let rounds = std::env::var("MOQP_FUZZ_ROUNDS").map_or(3_000, |rounds| rounds.parse().unwrap());
    let mut closed = 0;
    let mut connected = 0;
    for round in 0..rounds {
        let mut random = Choices::random(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(round + 1));
        let settings = MoQSettings::default()
            .with_events(EventSettings::default().with_frames(true).with_stats(true))
            .with_buffering_thresholds(
                BufferingThresholds::default()
                    .with_per_stream_receive(50)
                    .with_per_session_receive(200),
            );
        let mut solo = Solo::with(
            version,
            role,
            TransportType::Quic,
            Setup::default(),
            settings,
        )
        .unwrap();
        if round % 2 == 0 {
            solo.uni(CONTROL, &setup(version, Setup::default()), false);
            solo.give_credit();
        }
        for _ in 0..60 {
            random_step(&mut solo, role, &mut random);
        }
        connected += u32::from(matches!(solo.end.events.first(), Some(Event::Setup(_))));
        solo.input(TransportInput::SessionEnd { code: None });
        assert!(solo.end.closed().is_some());
        assert_eq!(solo.end.session.leftovers(), []);
        closed += u32::from(solo.end.close.is_some());
        assert_eq!(solo.end.session.poll_timeout(), None);
    }
    // Enough of both kinds, so that the test is worth something.
    let rounds = rounds as u32;
    assert!(connected > rounds / 4, "{connected} of {rounds}");
    assert!((rounds / 10..rounds).contains(&closed), "{closed}");
}

/// A message that a peer could send, on a stream where it may make sense.
fn random_message(version: Version, role: Role, random: &mut Choices) -> Bytes {
    let id = peer_id(role) + 2 * random.next(6) as u64;
    let alias = random.next(3) as u64;
    let on_request = |update, frame| {
        let request = [FrameType::Subscribe, FrameType::Publish][usize::from(id % 4 > 1)];
        encoded_on(version, request, update, frame)
    };
    match random.next(16) {
        0..3 => setup(version, Setup::default()),
        3 => refused_request(version, id),
        4 | 5 => raw_subscribe(version, id),
        6 | 7 => raw_publish(version, id, alias),
        8 => goaway_frame(version, role, ""),
        9 => {
            let subscribe_ok = SubscribeOk::default();
            let frame = Frame::SubscribeOk {
                track_alias: alias,
                subscribe_ok,
            };
            on_request(false, frame)
        }
        10 => {
            let ok = PublishOk::default();
            encoded_on(version, FrameType::Publish, false, Frame::PublishOk(ok))
        }
        11 => {
            let publish_done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
            let frame = Frame::PublishDone {
                stream_count: Some(alias),
                publish_done,
            };
            on_request(false, frame)
        }
        12 => {
            let params = RequestUpdateParameters::default();
            let frame = Frame::RequestUpdate {
                request_id: id,
                params,
            };
            on_request(true, frame)
        }
        13 => {
            let error = RequestError::new(RequestErrorCode::TIMEOUT, "");
            on_request(false, Frame::RequestError(error))
        }
        14 => hex("F0 132B3E28 0000"),
        _ => {
            let mut data = subgroup().to_vec();
            data[1] = alias as u8;
            data.into()
        }
    }
}

fn random_command(random: &mut Choices) -> Command {
    let mine = RequestId::Local(random.next(4) as u64);
    let any = match random.next(3) {
        0 => mine,
        _ => RequestId::Peer(random.next(4) as u64),
    };
    let control = |request_id, message| Command::Control {
        request_id,
        message,
    };
    match random.next(12) {
        0 if random.next(4) == 0 => Command::Drain,
        1 if random.next(2) == 0 => Command::Goaway(goaway("", Some(ONE_SECOND))),
        2 | 3 => control(mine, Message::Subscribe(SubscribeRequest::new(track("a")))),
        4 => control(mine, Message::Publish(PublishRequest::new(track("c")))),
        5 | 6 => control(any, Message::SubscribeOk(SubscribeOk::default())),
        7 | 8 => control(any, Message::PublishOk(PublishOk::default())),
        9 => control(any, Message::RequestUpdateOk(RequestUpdateOk::default())),
        10 => control(any, refused(RequestErrorCode::TIMEOUT)),
        _ => Command::Cancel {
            request_id: any,
            code: Some(ResetStreamErrorCode::CANCELLED),
        },
    }
}

fn random_step(solo: &mut Solo, role: Role, random: &mut Choices) {
    let stream_id = match random.next(4) {
        0 => StreamId::Local(random.next(5) as u64),
        _ => StreamId::Peer(random.next(6) as u64),
    };
    let code = ResetStreamErrorCode::CANCELLED;
    match random.next(30) {
        0..4 => solo.input(TransportInput::NewUniStream { stream_id }),
        4..7 => solo.input(TransportInput::NewBidiStream { stream_id }),
        7..18 => {
            let mut data = match random.next(8) {
                0 => (0..random.next(20))
                    .map(|_| random.next(256) as u8)
                    .collect(),
                _ => random_message(solo.version, role, random).to_vec(),
            };
            match random.next(12) {
                0 if !data.is_empty() => {
                    let at = random.next(data.len());
                    data[at] = random.next(256) as u8;
                }
                1 | 2 => data.truncate(random.next(data.len() + 1)),
                _ => {}
            }
            let fin = random.next(16) == 0;
            solo.data(stream_id, &data, fin);
        }
        18 if random.next(4) == 0 => solo.input(TransportInput::ResetStream { stream_id, code }),
        19 if random.next(4) == 0 => solo.input(TransportInput::StopSending { stream_id, code }),
        20 => solo.input(TransportInput::Finished { stream_id }),
        21 => {
            let data = vec![0, random.next(3) as u8, 0, 0, 0x80, b'x'];
            solo.input(TransportInput::Datagram(data.into()));
        }
        22 => solo.give_credit(),
        23..28 => {
            let command = random_command(random);
            let _ = solo.command(command);
        }
        _ => solo.wait(Duration::from_millis(random.next(400) as u64)),
    }
}
