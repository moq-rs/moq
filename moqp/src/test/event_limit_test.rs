//! How many events wait for an application that is behind with them, and how it goes on.

use bytes::Bytes;
use rstest::rstest;
use sansio::Protocol;

use super::moq_session_test_common::*;
use super::request_stream_limits_test::*;
use crate::code::RequestErrorCode;
use crate::event_queue::{MAX_REQUIRED_BYTES, MAX_REQUIRED_EVENTS};
use crate::framer::{Frame, FrameType};
use crate::message::{
    ControlMessage, Fetch, FetchOk, Goaway, Namespace, PublishBlocked, PublishNamespace,
    PublishNamespaceOk, PublishOk, PublishRequest, RequestUpdateOk, Setup, SubscribeNamespace,
    SubscribeNamespaceOk, SubscribeRequest, SubscribeTracks, SubscribeTracksOk, TrackStatus,
    TrackStatusOk,
};
use crate::parameter::{AuthToken, RequestUpdateParameters};
use crate::session::request_stream::MAX_UNREAD_REQUEST_BYTES;
use crate::track::{AbsoluteLocation, TrackNamespace};
use crate::transport::{StreamId, TransportAction, TransportInput};
use crate::{Command, Event, Ready, RequestId, Role, Timed, Version};

use ControlMessage as Message;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use Version::{Draft18, Draft22};

/// All that a peer can ask for.
const REQUESTS: [FrameType; 7] = [
    FrameType::Subscribe,
    FrameType::Publish,
    FrameType::Fetch,
    FrameType::TrackStatus,
    FrameType::PublishNamespace,
    FrameType::SubscribeNamespace,
    FrameType::SubscribeTracks,
];

/// Of the request with the number `index`, from 0 on.
fn stream(index: u64) -> StreamId {
    StreamId::Peer(4 * index + 1)
}

fn server(version: Version, max_events: usize) -> Solo {
    let mut server = with_setup(version, Server, Setup::default(), Setup::default());
    server.end.events.clear();
    server.actions.clear();
    server.end.session.set_max_events(max_events);
    server
}

fn waiting(solo: &Solo) -> usize {
    solo.end.session.waiting_events()
}

/// The peer makes this request, and how we accept it.
fn request_and_ok(version: Version, kind: FrameType, request_id: u64) -> (Bytes, Message) {
    let (name, namespace) = (track("b"), TrackNamespace::new(["a"]));
    let (frame, ok) = match kind {
        FrameType::Subscribe => return (raw_subscribe(version, request_id), subscribe_ok()),
        FrameType::Publish => (
            Frame::Publish {
                request_id,
                track_alias: 7,
                publish: PublishRequest::new(name),
            },
            PublishOk::default().into(),
        ),
        FrameType::Fetch => (
            Frame::Fetch {
                request_id,
                fetch: Fetch::new(name),
            },
            FetchOk::new(AbsoluteLocation::new(0, 0), false).into(),
        ),
        FrameType::TrackStatus => (
            Frame::TrackStatus {
                request_id,
                track_status: TrackStatus::new(name),
            },
            TrackStatusOk::default().into(),
        ),
        FrameType::PublishNamespace => (
            Frame::PublishNamespace {
                request_id,
                publish_namespace: PublishNamespace::new(namespace),
            },
            PublishNamespaceOk::default().into(),
        ),
        FrameType::SubscribeNamespace => (
            Frame::SubscribeNamespace {
                request_id,
                subscribe_namespace: SubscribeNamespace::new(namespace),
            },
            SubscribeNamespaceOk::default().into(),
        ),
        FrameType::SubscribeTracks => (
            Frame::SubscribeTracks {
                request_id,
                subscribe_tracks: SubscribeTracks::new(namespace),
            },
            SubscribeTracksOk::default().into(),
        ),
    };
    (encoded(version, frame), ok)
}

fn goaway(version: Version, kind: FrameType) -> Bytes {
    let goaway = Goaway::default();
    let frame = Frame::Goaway {
        goaway,
        request_id: None,
    };
    encoded_on(version, kind, true, frame)
}

fn is_reset(action: &TransportAction) -> bool {
    matches!(action, TransportAction::ResetStream { .. })
}

/// A SUBSCRIBE for a track of its own, because draft 18 allows only one for each.
pub(super) fn subscribe(version: Version, index: u64) -> Bytes {
    let mut subscribe = SubscribeRequest::new(track("a"));
    subscribe.full_track_name.track_name = index.to_string().into();
    let request_id = 2 * index;
    let frame = Frame::Subscribe {
        request_id,
        subscribe,
    };
    encoded(version, frame)
}

/// The ID of each request that has arrived.
fn openings(events: &[Event]) -> Vec<RequestId> {
    let openings = events.iter().filter_map(|event| match event {
        Event::Control {
            request_id,
            message: Message::Subscribe(_),
        } => Some(*request_id),
        _ => None,
    });
    openings.collect()
}

// --- New requests

/// Nobody asks for events. What has come and gone without being read costs nothing, and the rest
/// is there when somebody asks.
#[rstest]
fn requests_that_come_and_go(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] by_request: bool,
) {
    const COUNT: u64 = 10_000;
    let mut server = server(version, MAX_REQUIRED_EVENTS);
    if by_request {
        server.end.take_by_request(Choices::random(1));
    }
    server.set_takes_events(false);
    for index in 0..COUNT {
        let (stream_id, code) = (stream(index), CANCELLED);
        // The checks after each input would take most of the time.
        let session = &mut server.end.session;
        for input in [
            TransportInput::NewBidiStream { stream_id },
            TransportInput::StreamData {
                stream_id,
                data: subscribe(version, index),
                fin: false,
            },
            TransportInput::ResetStream { stream_id, code },
        ] {
            session.handle_read(Timed::new(server.now, input)).unwrap();
        }
    }
    server.set_takes_events(false);
    assert_eq!(waiting(&server), MAX_REQUIRED_EVENTS);
    let resets = server.actions.iter().filter(|action| is_reset(action));
    assert_eq!(resets.count() as u64, COUNT, "each of them has an end");
    for index in COUNT..COUNT + 5 {
        server.bidi(stream(index), &subscribe(version, index), false);
    }
    assert_eq!(waiting(&server), MAX_REQUIRED_EVENTS);

    server.set_takes_events(true);
    let unread = MAX_REQUIRED_EVENTS as u64 / 2;
    let seen = openings(&server.end.events);
    let open = (unread..unread + 5).map(Peer);
    if by_request {
        assert!(open.eq(seen), "nobody hears of the others");
    } else {
        assert!((0..unread).map(Peer).chain(open).eq(seen));
    }
    assert_eq!(server.end.open().len(), 5);
    server.assert_open();
}

/// A few large ones are as much as many small ones.
#[rstest]
fn large_requests(#[values(Draft18, Draft22)] version: Version) {
    const COUNT: u64 = 50;
    const SIZE: usize = 60_000;
    let mut server = server(version, MAX_REQUIRED_EVENTS);
    server.set_takes_events(false);
    for index in 0..COUNT {
        let mut subscribe = SubscribeRequest::new(track("b"));
        subscribe.params.auth_tokens = vec![AuthToken::UseValue {
            token_type: 0,
            token_value: vec![b'x'; SIZE].into(),
        }];
        // Draft 18 allows only one of each track.
        subscribe.full_track_name.track_name = index.to_string().into();
        let request_id = 2 * index;
        let frame = Frame::Subscribe {
            request_id,
            subscribe,
        };
        server.bidi(stream(index), &encoded(version, frame), false);
    }
    let most = MAX_REQUIRED_BYTES / SIZE + 1;
    assert_eq!(waiting(&server), most);
    server.set_takes_events(true);
    assert!((0..COUNT).map(Peer).eq(openings(&server.end.events)));
    server.assert_open();
}

/// They wait on their streams, where they can still end.
#[rstest]
fn ends_of_new_requests(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_reset: bool,
) {
    for kind in REQUESTS {
        let run = |is_behind: bool| {
            // All is full as long as one event waits.
            let mut server = server(version, 1);
            server.set_takes_events(!is_behind);
            server.bidi(stream(0), &subscribe(version, 0), false);
            let (data, _) = request_and_ok(version, kind, 2);
            server.bidi(stream(1), &data, !is_reset);
            if is_reset {
                let (stream_id, code) = (stream(1), CANCELLED);
                server.input(TransportInput::ResetStream { stream_id, code });
            }
            assert_eq!(waiting(&server), usize::from(is_behind));
            server.set_takes_events(true);
            server.assert_open();
            server.end
        };
        let (expected, end) = (run(false), run(true));
        if is_reset {
            assert_eq!(end.events.len(), 1, "{kind:?}: {:?}", end.events);
        } else {
            assert_eq!(end.events, expected.events, "{kind:?}");
        }
        assert_eq!(end.open(), expected.open(), "{kind:?}");
    }
}

/// Four events of the first request wait, and that is all that there may be. The application takes
/// the output by hand.
fn full_server(version: Version) -> Solo {
    let kind = FrameType::Subscribe;
    let mut server = server(version, 4);
    for index in 0..2 {
        server.bidi(stream(index), &subscribe(version, index), false);
        server.control(Peer(index), subscribe_ok()).unwrap();
    }
    server.end.events.clear();
    while server.end.session.poll_ready().is_some() {}
    server.set_takes_events(false);
    let many = updates(version, kind, 100, 10, &Default::default());
    server.data(stream(0), &many, false);
    assert_eq!(waiting(&server), 4);
    server
}

/// Not with each event that the application takes, but when half of them are gone.
#[rstest]
fn there_is_room_again_at_half(#[values(Draft18, Draft22)] version: Version) {
    let mut server = full_server(version);
    let mut left = Vec::new();
    while server.end.session.poll_request_update(Peer(0)).is_some() {
        left.push(waiting(&server));
    }
    assert_eq!(left, [3, 4, 3, 4, 3, 4, 3, 2, 1, 0]);
}

/// One new request can always wait, and one event of each request that is open.
#[rstest]
fn there_is_always_room_for_one(#[values(Draft18, Draft22)] version: Version) {
    let kind = FrameType::Subscribe;
    let mut server = full_server(version);
    server.data(stream(1), &goaway(version, kind), false);
    assert_eq!(waiting(&server), 5);
    server.data(stream(1), &small_update(version, kind, 200), false);
    for index in 2..4 {
        server.bidi(stream(index), &subscribe(version, index), false);
        assert_eq!(waiting(&server), 6);
    }
    let session = &mut server.end.session;
    assert!(session.poll_request_event(Peer(1)).is_some());
    assert_eq!(session.waiting_events(), 6, "then the update is read");
    assert!(session.poll_request_update(Peer(1)).is_some());
    assert_eq!(session.waiting_events(), 5);
    assert!(session.poll_request().is_some());
    assert_eq!(session.waiting_events(), 5, "then comes the next request");
    assert!(session.poll_request().is_some());
    assert!(session.poll_request().is_none());
    session.check_counters();
}

/// What nobody takes any more leaves room as well.
#[rstest]
#[case::discarded(false)]
#[case::dead(true)]
fn room_of_a_request_that_is_gone(
    #[values(Draft18, Draft22)] version: Version,
    #[case] has_ended: bool,
) {
    let mut server = full_server(version);
    for index in 2..4 {
        server.bidi(stream(index), &subscribe(version, index), false);
    }
    assert_eq!(waiting(&server), 5);
    if has_ended {
        let (stream_id, code) = (stream(0), CANCELLED);
        server.input(TransportInput::ResetStream { stream_id, code });
        // Nobody can answer the updates, so they go when somebody asks what there is.
        let ready = server.end.session.poll_ready();
        assert_eq!(ready, Some(Ready::Request));
        assert_eq!(waiting(&server), 3, "both requests, and the cancellation");
    } else {
        let cancel = Command::Cancel {
            request_id: Peer(0),
            code: Some(CANCELLED),
        };
        server.command(cancel).unwrap();
        server.end.session.discard(Peer(0));
        assert_eq!(waiting(&server), 2);
    }
    server.end.session.check_counters();
}

/// No event comes of them, so they need no room.
#[rstest]
fn new_requests_when_the_session_is_ending(#[values(Draft18, Draft22)] version: Version) {
    let mut server = server(version, 1);
    server.set_takes_events(false);
    for index in 0..3 {
        server.bidi(stream(index), &subscribe(version, index), false);
    }
    assert_eq!(waiting(&server), 1);
    server.command(Command::Drain).unwrap();
    for index in 1..3 {
        let code = server.refused_with(stream(index), FrameType::Subscribe);
        assert_eq!(code, RequestErrorCode::GOING_AWAY);
    }
    server.set_takes_events(true);
    assert_eq!(openings(&server.end.events), [Peer(0)]);
    server.assert_open();
}

// --- What follows a request

/// The transport stops reading the stream, and goes on when the application reads.
#[rstest]
fn reports_without_end(
    #[values(Draft18, Draft22)] version: Version,
    #[values(FrameType::SubscribeNamespace, FrameType::SubscribeTracks)] kind: FrameType,
) {
    let mut client = with_setup(version, Client, Setup::default(), Setup::default());
    let prefix = TrackNamespace::new(["a"]);
    let (message, ok) = if kind == FrameType::SubscribeNamespace {
        (
            Message::SubscribeNamespace(SubscribeNamespace::new(prefix)),
            Frame::SubscribeNamespaceOk(SubscribeNamespaceOk::default()),
        )
    } else {
        (
            Message::SubscribeTracks(SubscribeTracks::new(prefix)),
            Frame::SubscribeTracksOk(SubscribeTracksOk::default()),
        )
    };
    let stream_id = accepted_by_peer(&mut client, message, kind, ok);
    client.set_takes_events(false);
    let stop = TransportAction::SetReadable {
        stream_id,
        enabled: false,
    };
    let mut count = 0;
    while !client.actions.contains(&stop) {
        let suffix = TrackNamespace::new([format!("{count:0>100}")]);
        let report = if kind == FrameType::SubscribeNamespace {
            Frame::Namespace(Namespace::new(suffix))
        } else {
            Frame::PublishBlocked(PublishBlocked::new(suffix, "a"))
        };
        client.data(stream_id, &encoded_on(version, kind, true, report), false);
        count += 1;
    }
    let most = MAX_REQUIRED_EVENTS + MAX_UNREAD_REQUEST_BYTES / 100;
    assert!((MAX_REQUIRED_EVENTS + 1..most).contains(&count), "{count}");
    assert_eq!(waiting(&client), MAX_REQUIRED_EVENTS);
    client.set_takes_events(true);
    let go_on = TransportAction::SetReadable {
        stream_id,
        enabled: true,
    };
    assert!(client.actions.ends_with(&[go_on]));
    let reports = client.end.events.iter().map(|event| match event {
        Event::Control { message, .. } => match message {
            Message::Namespace(Namespace {
                track_namespace_suffix: suffix,
            })
            | Message::PublishBlocked(PublishBlocked {
                track_namespace_suffix: suffix,
                ..
            }) => suffix.0[0].clone(),
            _ => panic!("{message:?}"),
        },
        _ => panic!("{event:?}"),
    });
    let expected = (0..count).map(|index| Bytes::from(format!("{index:0>100}")));
    assert!(reports.eq(expected));
    client.assert_open();
}

/// Each request can have one event in the queue, whatever the others do.
#[rstest]
fn a_busy_request_does_not_stop_the_others(#[values(Draft18, Draft22)] version: Version) {
    let kind = FrameType::Subscribe;
    let mut server = server(version, 4);
    for index in 0..3 {
        server.bidi(stream(index), &subscribe(version, index), false);
        server.control(Peer(index), subscribe_ok()).unwrap();
    }
    server.end.events.clear();
    server.set_takes_events(false);
    let many = updates(version, kind, 6, 10, &Default::default());
    server.data(stream(0), &many, false);
    assert_eq!(waiting(&server), 4);
    for index in 1..3 {
        server.data(stream(index), &goaway(version, kind), false);
        let update = small_update(version, kind, 24 + 2 * index);
        server.data(stream(index), &update, false);
        assert_eq!(waiting(&server), 4 + index as usize);
    }
    server.set_takes_events(true);
    assert_eq!(server.end.events.len(), 10 + 2 * 2);
    server.assert_open();
}

/// The messages that came before a FIN are still read, and those before a reset are not. In both
/// cases, the request has the same end as if all had been read at once.
#[rstest]
fn ends_of_held_requests(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_reset: bool,
    #[values(false, true)] by_request: bool,
) {
    for kind in REQUESTS {
        if kind == FrameType::TrackStatus {
            continue; // Nothing follows it.
        }
        let run = |is_behind: bool| {
            let mut server = server(version, 1);
            if by_request {
                server.end.take_by_request(Choices::random(1));
            }
            let (data, ok) = request_and_ok(version, kind, 0);
            server.bidi(stream(0), &data, false);
            server.control(Peer(0), ok).unwrap();
            server.end.events.clear();
            server.set_takes_events(!is_behind);
            server.data(stream(0), &goaway(version, kind), false);
            let update = small_update(version, kind, 2);
            server.data(stream(0), &update, !is_reset);
            if is_reset {
                let (stream_id, code) = (stream(0), CANCELLED);
                server.input(TransportInput::ResetStream { stream_id, code });
            }
            if is_behind {
                assert!((1..3).contains(&waiting(&server)), "{kind:?}");
            }
            server.set_takes_events(true);
            server.assert_open();
            let data = std::mem::take(&mut server.end.data);
            (
                std::mem::take(&mut server.end.events),
                data,
                server.end.open(),
            )
        };
        let (mut expected, expected_data, expected_open) = run(false);
        let (mut events, data, open) = run(true);
        let is_update = |event: &Event| {
            let Event::Control { message, .. } = event else {
                return false;
            };
            matches!(message, Message::RequestUpdate(_))
        };
        // Nobody can answer an update of a request that is over.
        let is_over = !expected_open.iter().any(|(id, _)| *id == Peer(0));
        assert!(is_over || !is_reset, "{kind:?}");
        if is_over {
            events.retain(|event| !is_update(event));
            expected.retain(|event| !is_update(event));
        } else {
            assert!(events.iter().any(is_update));
            assert_eq!(open, expected_open, "{kind:?}");
        }
        assert_eq!(events, expected, "{kind:?}");
        assert_eq!(data, expected_data, "{kind:?}");
    }
}

/// The answer to our update is behind an update of the peer. It comes when the application has
/// read that one, answered or not. A GOAWAY behind both is not seen earlier either.
#[rstest]
fn an_answer_behind_an_unread_update(#[values(Draft18, Draft22)] version: Version) {
    let kind = FrameType::Publish;
    let mut client = with_setup(version, Client, Setup::default(), Setup::default());
    client.end.session.set_max_events(1);
    let stream_id = publish_as_client(&mut client);
    client.end.take_by_request(Choices::random(1));
    let update = update_to(Local(0), RequestUpdateParameters::default());
    client.control(Local(1), update).unwrap();

    client.set_takes_events(false);
    client.data(stream_id, &small_update(version, kind, 1), false);
    let ok = Frame::RequestUpdateOk(RequestUpdateOk::default());
    client.data(stream_id, &encoded_on(version, kind, true, ok), false);
    client.data(stream_id, &goaway(version, kind), false);
    let next_update = small_update(version, kind, 3);
    client.data(stream_id, &next_update, false);
    for _ in 0..3 {
        client.wait(std::time::Duration::from_secs(1_000));
    }
    assert_eq!(waiting(&client), 1, "the others wait on the stream");
    assert_eq!(client.end.events, []);

    client.set_takes_events(true);
    let events = &client.end.events;
    let answers = events.iter().filter(|event| {
        let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
        **event == control(Local(1), ok)
    });
    assert_eq!(answers.count(), 1);
    assert_eq!(events.len(), 4, "{events:?}");
    for id in 0..2 {
        client.control(Peer(id), update_ok(0)).unwrap();
    }
    let update = update_to(Local(0), RequestUpdateParameters::default());
    client.control(Local(2), update).unwrap();
    client.assert_open();
}

// --- Both directions

/// Which streams have no credit for a while.
#[derive(Debug, Clone, Copy, PartialEq)]
enum NoCredit {
    Stream,
    Connection,
}

/// Both sides of a PUBLISH update it, and answer each update in the end. The queues for events are
/// full on both sides, the side that answers does not read because of its own answers, and the
/// streams have no credit. As soon as they do, everything goes on, and each answer comes once.
#[rstest]
fn both_sides_are_full(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] publisher: Role,
    #[values(None, Some(NoCredit::Stream), Some(NoCredit::Connection))] no_credit: Option<NoCredit>,
    #[values(false, true)] by_request: bool,
) {
    const UPDATES: u64 = 20;
    for_random_orders(10, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        let subscriber = other(publisher);
        let publish = |name| Message::Publish(PublishRequest::new(track(name)));
        for (id, name) in ["a", "b"].into_iter().enumerate() {
            let id = id as u64;
            pair.control(publisher, Local(id), publish(name)).unwrap();
            pair.run(&mut Choices::default());
            let ok = Message::PublishOk(PublishOk::default());
            pair.control(subscriber, Peer(id), ok).unwrap();
            pair.run(&mut Choices::default());
        }
        for role in ROLES {
            pair.take_events(role);
            pair.end(role).session.set_max_events(1 + choices.next(4));
            if by_request {
                let order = Choices::random(1 + choices.next(1 << 20) as u64);
                pair.end(role).take_by_request(order);
            }
        }
        // That of the other side never stops reading.
        pair.end(subscriber)
            .session
            .set_max_unwritten_request_bytes(10);
        pair.late_written = true;
        pair.window = 0;
        pair.split = 1 + choices.next(8);
        let of = |role, track| {
            if role == publisher {
                Local(track)
            } else {
                Peer(track)
            }
        };

        let mut sent = [0; 2];
        for step in 0..30_000 {
            if step == 200
                && let Some(no_credit) = no_credit
            {
                let streams = pair.request_streams();
                let count = if no_credit == NoCredit::Stream { 1 } else { 2 };
                pair.withheld.extend(&streams[..count]);
            }
            let has_credit = step >= 2_000;
            if step == 2_000 {
                pair.withheld.clear();
            }
            let role = ROLES[choices.next(2)];
            let takes_events = has_credit || choices.next(2) == 0;
            pair.set_takes_events(role, takes_events);
            match choices.next(6) {
                0 if sent[index(role)] < UPDATES => {
                    let request = of(role, choices.next(2) as u64);
                    let update = update_to(request, RequestUpdateParameters::default());
                    let id = Local(10 + sent[index(role)]);
                    let is_sent = pair.control(role, id, update).is_ok();
                    sent[index(role)] += u64::from(is_sent);
                }
                1 => {
                    let open = pair.end(role).open().into_iter();
                    let of_peer =
                        open.filter(|(id, kind)| *kind == Kind::Update && matches!(id, Peer(_)));
                    let of_peer: Vec<_> = of_peer.collect();
                    if !of_peer.is_empty() {
                        let (id, _) = of_peer[choices.next(of_peer.len())];
                        pair.control(role, id, update_ok(0)).unwrap();
                    }
                }
                _ => {
                    pair.step(choices);
                }
            }
            for end in &pair.ends {
                // What was there, and one for each request.
                assert!(end.session.waiting_events() <= 4 + 3);
            }
            let is_done = sent == [UPDATES; 2] && pair.ends.iter().all(|end| end.open().len() == 2);
            if has_credit && is_done {
                break;
            }
        }
        for role in ROLES {
            let events = pair.take_events(role);
            let answers = events.iter().filter_map(|event| match event {
                Event::Control {
                    request_id,
                    message: Message::RequestUpdateOk(_),
                } => Some(*request_id),
                Event::Control {
                    message: Message::RequestUpdate(_),
                    ..
                } => None,
                _ => panic!("{event:?}"),
            });
            let mut answers: Vec<_> = answers.collect();
            answers.sort();
            assert!((10..10 + UPDATES).map(Local).eq(answers), "{sent:?}");
        }
    });
}
