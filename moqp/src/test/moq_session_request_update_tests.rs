use bytes::Bytes;
use rstest::rstest;

use super::moq_session_test_common::*;
use super::{hex, is_api_error};
use crate::code::{PublishDoneStatusCode, RequestErrorCode, SessionCloseErrorCode};
use crate::filter::{LocationFilter, RangeFilter, RangeFilterType};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{
    ControlMessage, PublishOk, PublishRequest, RequestUpdate, RequestUpdateOk, Setup, SubscribeOk,
    SubscribeRequest,
};
use crate::parameter::{
    FillParameters, PublishOkParameters, RequestUpdateParameters, SubscribeParameters,
};
use crate::property::{PropertyValue, encode_properties};
use crate::settings::MoQSettings;
use crate::track::AbsoluteLocation;
use crate::transport::{StreamId, TransportInput, TransportType};
use crate::varint::Cursor;
use crate::{Error, Event, RequestId, Role, Version, property};

use ControlMessage as Message;
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

fn update(request_id: RequestId, forward: bool) -> Message {
    let params = RequestUpdateParameters::default().with_forward(forward);
    Message::RequestUpdate(RequestUpdate::new(request_id, params))
}

fn update_to(request_id: RequestId, filter: LocationFilter) -> Message {
    let params = RequestUpdateParameters::default().with_filter(filter);
    Message::RequestUpdate(RequestUpdate::new(request_id, params))
}

fn update_ok() -> Message {
    Message::RequestUpdateOk(RequestUpdateOk::default())
}

fn update_frame(request_id: u64) -> Frame {
    Frame::RequestUpdate {
        request_id,
        params: RequestUpdateParameters::default(),
    }
}

/// A subscription that the peer has made with the Request ID 0, accepted.
fn serving(version: Version, setup: Setup) -> Solo {
    let quic = TransportType::Quic;
    let settings = MoQSettings::default();
    let mut solo = Solo::with(version, Server, quic, setup, settings).unwrap();
    let peer_setup = encoded(version, Frame::Setup(Setup::default()));
    solo.uni(CONTROL, &peer_setup, false);
    solo.give_credit();
    solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
    let ok = Message::SubscribeOk(SubscribeOk::default());
    solo.control(Peer(0), ok).unwrap();
    solo.end.events.clear();
    solo.take_actions();
    solo
}

fn send_update(solo: &mut Solo, request_id: u64) {
    let frame = update_frame(request_id);
    let data = encoded_on(solo.version, FrameType::Subscribe, true, frame);
    solo.data(StreamId::Peer(1), &data, false);
}

const UPDATE_ANSWER: StreamContext = StreamContext::Request {
    request: FrameType::Subscribe,
    update: true,
};

fn done_with(code: PublishDoneStatusCode) -> Received {
    Received::default().done(code)
}

// ---------------------------------------------------------------------------

#[rstest]
fn an_update_changes_the_subscription(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let now = pair.now;
    pair.control(Client, Local(1), update(Local(0), false))
        .unwrap();
    pair.run(&mut Choices::default());
    let event = control(Peer(1), update(Peer(0), false));
    assert_eq!(pair.take_events(Server), [event]);
    // It counts from the answer on.
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), object(A, 0, 0, 0, now))
        .unwrap();
    pair.control(Server, Peer(1), update_ok()).unwrap();
    let result = pair.write(Server, Peer(0), object(A, 0, 1, 0, now));
    assert!(is_api_error(&result.unwrap_err()), "paused");
    pair.run(&mut Choices::default());
    let event = control(Local(1), update_ok());
    assert_eq!(pair.take_events(Client), [event]);
    // The names are free again, and the answer comes once.
    let result = pair.control(Server, Peer(1), update_ok());
    assert_eq!(result, Err(Error::UnknownId));

    let filter = LocationFilter::AbsoluteStart(AbsoluteLocation::new(1, 0));
    pair.control(Client, Local(1), update_to(Local(0), filter))
        .unwrap();
    pair.control(Client, Local(2), update(Local(0), true))
        .unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(2), update_ok()).unwrap();
    pair.control(Server, Peer(3), update_ok()).unwrap();
    let result = pair.write(Server, Peer(0), object(A, 0, 1, 0, now));
    assert!(is_api_error(&result.unwrap_err()), "the filter");
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.write(Server, Peer(0), datagram(1, 0, "x", now))
        .unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let received = pair.received(Client, Local(0));
    assert_eq!(received.streams, ["group 0: 0/0 end"]);
    assert_eq!(received.done, Some(Done::TRACK_ENDED));
    pair.assert_clean();
}

/// 9.5: the answers have no ID, so they go out in the order of the updates.
#[rstest]
fn answers_go_out_in_order(#[values(Draft18, Draft22)] version: Version) {
    for order in [[1, 2, 3], [3, 2, 1], [2, 3, 1], [3, 1, 2]] {
        let mut solo = serving(version, Setup::default());
        for id in 1..=3 {
            send_update(&mut solo, 2 * id);
        }
        for id in order {
            let ok = RequestUpdateOk::default().with_largest(AbsoluteLocation::new(id, 0));
            let result = solo.control(Peer(id), Message::RequestUpdateOk(ok));
            assert_eq!(result, Ok(()));
            let sent = solo.sent_frames(StreamId::Peer(1), UPDATE_ANSWER).len();
            if order == [3, 2, 1] {
                assert_eq!(sent, if id == 1 { 3 } else { 0 });
                if id > 1 {
                    let again = solo.control(Peer(id), update_ok());
                    assert_eq!(again, Err(Error::UnknownId));
                }
            }
        }
        let groups: Vec<_> = solo
            .sent_frames(StreamId::Peer(1), UPDATE_ANSWER)
            .into_iter()
            .map(|frame| match frame {
                Frame::RequestUpdateOk(ok) => ok.largest.unwrap().group,
                frame => panic!("{frame:?}"),
            })
            .collect();
        assert_eq!(groups, [1, 2, 3]);
        solo.assert_open();
    }
}

/// 9.5: the publisher has to end the subscription.
#[rstest]
fn a_failed_update(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let now = pair.now;
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), object(A, 0, 0, 0, now))
        .unwrap();
    for id in 1..=2 {
        pair.control(Client, Local(id), update(Local(0), true))
            .unwrap();
    }
    pair.run(&mut Choices::default());
    pair.take_events(Server);
    let error = refused(RequestErrorCode::UNAUTHORIZED);
    pair.control(Server, Peer(1), error.clone()).unwrap();
    let events = pair.take_events(Server);
    let expected = [
        Event::DeliveryCancelled {
            request_id: Peer(0),
            data_stream_id: A,
            code: CANCELLED,
        },
        Event::Cancel {
            request_id: Peer(0),
            code: Some(CANCELLED),
        },
    ];
    assert_eq!(events, expected);
    // All of it is over, the second update too.
    let result = pair.control(Server, Peer(2), update_ok());
    assert_eq!(result, Err(Error::UnknownId));
    pair.run(&mut Choices::default());
    let events = pair.take_events(Client);
    assert_eq!(events[0], control(Local(1), error));
    rejected_with(&events[1..], Local(2));
    let received = pair.received(Client, Local(0));
    assert_eq!(received.done, Some(Done::UPDATE_FAILED));
    assert!(received.streams[0].contains("reset"), "{received:?}");
    pair.assert_clean();
}

/// The publisher of a PUBLISH may ask too, and the subscriber may refuse.
#[rstest]
fn updates_of_a_publish_in_both_directions(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] accept: bool,
) {
    let mut pair = Pair::connected(version, Options::default());
    let publish = Message::Publish(PublishRequest::new(track("a")));
    pair.control(Client, Local(0), publish).unwrap();
    let result = pair.control(Client, Local(1), update(Local(0), true));
    assert!(is_api_error(&result.unwrap_err()), "not accepted yet");
    pair.run(&mut Choices::default());
    let ok = Message::PublishOk(PublishOk::default());
    pair.control(Server, Peer(0), ok).unwrap();
    pair.run(&mut Choices::default());
    pair.take_events(Client);
    pair.take_events(Server);

    pair.control(Client, Local(1), update(Local(0), true))
        .unwrap();
    pair.control(Server, Local(0), update(Peer(0), true))
        .unwrap();
    pair.run(&mut Choices::default());
    let of_client = control(Peer(0), update(Local(0), true));
    let of_server = control(Peer(1), update(Peer(0), true));
    assert_eq!(pair.take_events(Client), [of_client]);
    assert_eq!(pair.take_events(Server), [of_server]);
    pair.control(Client, Peer(0), update_ok()).unwrap();
    let answer = if accept {
        update_ok()
    } else {
        refused(RequestErrorCode::NOT_SUPPORTED)
    };
    pair.control(Server, Peer(1), answer.clone()).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server), [control(Local(0), update_ok())]);
    let events = pair.take_events(Client);
    assert_eq!(events[0], control(Local(1), answer));
    if accept {
        assert_eq!(events.len(), 1);
        pair.write(Client, Local(0), track_ended()).unwrap();
        pair.run(&mut Choices::default());
        let expected = done_with(Done::TRACK_ENDED);
        assert_eq!(pair.received(Server, Peer(0)), expected);
    } else {
        let cancel = Event::Cancel {
            request_id: Local(0),
            code: Some(CANCELLED),
        };
        assert_eq!(events[1..], [cancel]);
        let expected = done_with(Done::UPDATE_FAILED);
        assert_eq!(pair.received(Server, Peer(0)), expected);
    }
    pair.assert_clean();
}

/// Everything at once, in many orders: each update has one answer or error.
#[rstest]
fn updates_and_the_end_cross(#[values(Draft18, Draft22)] version: Version) {
    let mut answered = 0;
    for_random_orders(2_000, |choices| {
        let mut pair = Pair::subscribed(version, Options::default());
        for id in 1..=3 {
            pair.control(Client, Local(id), update(Local(0), true))
                .unwrap();
        }
        let mut open = true;
        let mut waiting = Vec::new();
        loop {
            for event in pair.take_events(Server) {
                if let Event::Control { request_id, .. } = event {
                    waiting.push(request_id);
                }
            }
            match choices.next(6) {
                0 if open => {
                    open = false;
                    pair.write(Server, Peer(0), track_ended()).unwrap();
                }
                1 if !waiting.is_empty() => {
                    let index = choices.next(waiting.len());
                    let id = waiting.swap_remove(index);
                    let result = pair.control(Server, id, update_ok());
                    let expected = if open { Ok(()) } else { Err(Error::UnknownId) };
                    assert_eq!(result, expected);
                }
                _ if !pair.step(choices) && !open => break,
                _ => {}
            }
        }
        let events = pair.take_events(Client);
        assert_eq!(events.len(), 3);
        let is_ok = |event: &&Event| {
            matches!(
                event,
                Event::Control {
                    message: Message::RequestUpdateOk(_),
                    ..
                }
            )
        };
        answered += events.iter().filter(is_ok).count();
        let expected = done_with(Done::TRACK_ENDED);
        assert_eq!(pair.received(Client, Local(0)), expected);
        pair.assert_clean();
    });
    assert!((200..5_800).contains(&answered), "{answered}");
}

/// SET-18 and SET-19. Draft 18 has no such limit, so there the rest waits.
#[rstest]
fn too_many_updates(#[values(Draft18, Draft22)] version: Version) {
    let setup = Setup::default().with_max_request_updates(2);
    let mut solo = serving(version, setup.clone());
    for id in 1..=2 {
        send_update(&mut solo, 2 * id);
    }
    // An answer makes room.
    solo.control(Peer(1), update_ok()).unwrap();
    send_update(&mut solo, 6);
    solo.assert_open();
    assert_eq!(solo.end.events.len(), 3);
    send_update(&mut solo, 8);
    match version {
        Draft18 => {
            solo.assert_open();
            assert_eq!(solo.end.events.len(), 3);
            solo.control(Peer(2), update_ok()).unwrap();
            assert_eq!(solo.end.events.len(), 4);
        }
        Draft22 => assert_eq!(solo.closed_with(), Code::TOO_MANY_REQUEST_UPDATES),
    }

    // The other side of it.
    let mut solo = Solo::new(version, Client);
    solo.uni(CONTROL, &encoded(version, Frame::Setup(setup)), false);
    solo.give_credit();
    solo.take_actions();
    solo.control(Local(0), subscribe_to("a")).unwrap();
    let stream_id = created(&solo.actions);
    let ok = Frame::SubscribeOk {
        track_alias: 7,
        subscribe_ok: SubscribeOk::default(),
    };
    let ok = encoded_on(version, FrameType::Subscribe, false, ok);
    solo.data(stream_id, &ok, false);
    for id in 1..=2 {
        solo.control(Local(id), update(Local(0), true)).unwrap();
    }
    let result = solo.control(Local(3), update(Local(0), true));
    match version {
        Draft18 => assert_eq!(result, Ok(())),
        Draft22 => {
            assert!(is_api_error(&result.unwrap_err()));
            let frame = Frame::RequestUpdateOk(RequestUpdateOk::default());
            let ok = encoded_on(version, FrameType::Subscribe, true, frame);
            solo.data(stream_id, &ok, false);
            solo.control(Local(3), update(Local(0), true)).unwrap();
        }
    }
    solo.assert_open();
}

#[rstest]
fn updates_that_are_refused(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let result = pair.control(Client, Local(1), update(Local(5), true));
    assert_eq!(result, Err(Error::UnknownId));
    let result = pair.control(Client, Local(0), update(Local(0), true));
    assert_eq!(result, Err(Error::IdInUse));
    let result = pair.control(Server, Local(0), update(Peer(0), true));
    assert!(is_api_error(&result.unwrap_err()), "not the subscriber");
    if version == Draft18 {
        // It has none, and there is nothing that could stand in for it.
        let params = RequestUpdateParameters::default().with_fill(FillParameters::default());
        let fill = Message::RequestUpdate(RequestUpdate::new(Local(0), params));
        let result = pair.control(Client, Local(1), fill);
        assert!(matches!(result, Err(Error::NotSupported(_))));
    }
    // We cannot answer our own.
    pair.control(Client, Local(1), update(Local(0), true))
        .unwrap();
    let result = pair.control(Client, Local(1), update_ok());
    assert!(is_api_error(&result.unwrap_err()));
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Server).close, None);

    if version == Draft22 {
        // SET-16 again.
        let mut params = RequestUpdateParameters::default();
        // There is no Property Type 1 that holds a number.
        let value = hex("00 01 02");
        params.range_filters = vec![RangeFilter::new(RangeFilterType::ObjectProperty, value)];
        let mut solo = serving(version, Setup::default());
        let frame = Frame::RequestUpdate {
            request_id: 2,
            params,
        };
        let data = encoded_on(version, FrameType::Subscribe, true, frame);
        solo.data(StreamId::Peer(1), &data, false);
        let frames = solo.sent_frames(StreamId::Peer(1), UPDATE_ANSWER);
        assert!(matches!(
            &frames[0],
            Frame::RequestError(error) if error.error_code == RequestErrorCode::INVALID_FILTER
        ));
        // Not the application, so it has to be told.
        let cancel = Event::Cancel {
            request_id: Peer(0),
            code: Some(CANCELLED),
        };
        assert_eq!(solo.end.events, [cancel]);
        solo.assert_open();
    }
}

/// An update takes a Request ID like any request.
#[rstest]
fn the_ids_of_updates(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = serving(version, Setup::default());
    send_update(&mut solo, 2);
    solo.bidi(StreamId::Peer(2), &refused_request(version, 4), true);
    solo.assert_open();
    send_update(&mut solo, 4);
    assert_eq!(solo.closed_with(), Code::INVALID_REQUEST_ID);
}

/// Objects that only the new filter selects may arrive before the answer.
#[test]
fn a_filter_on_its_way() {
    let mut solo = Solo::connected(Draft22, Client);
    solo.give_credit();
    let range = |group| LocationFilter::AbsoluteRange {
        start: AbsoluteLocation::new(group, 0),
        end: AbsoluteLocation::new(group, 9),
    };
    // Two of them share an alias, so the session has to look at each object.
    let mut streams = Vec::new();
    for id in 0..2 {
        let subscribe = SubscribeRequest::new(track("a"))
            .with_params(SubscribeParameters::default().with_filter(range(id)));
        solo.take_actions();
        solo.control(Local(id), Message::Subscribe(subscribe))
            .unwrap();
        streams.push(created(&solo.actions));
        let ok = Frame::SubscribeOk {
            track_alias: 7,
            subscribe_ok: SubscribeOk::default(),
        };
        let ok = encoded_on(Draft22, FrameType::Subscribe, false, ok);
        solo.data(streams[id as usize], &ok, false);
    }
    let datagram = |solo: &mut Solo, group: u8| {
        let data = Bytes::copy_from_slice(&[0, 7, group, 0, 0x80, b'x']);
        solo.input(TransportInput::Datagram(data));
    };
    datagram(&mut solo, 3);
    solo.control(Local(2), update_to(Local(0), range(3)))
        .unwrap();
    datagram(&mut solo, 0);
    datagram(&mut solo, 3);
    let frame = Frame::RequestUpdateOk(RequestUpdateOk::default());
    let ok = encoded_on(Draft22, FrameType::Subscribe, true, frame);
    solo.data(streams[0], &ok, false);
    datagram(&mut solo, 0);
    datagram(&mut solo, 3);
    let received = Received::of(&solo.end.data, Local(0));
    assert_eq!(received.datagrams, ["0/0 x", "3/0 x", "3/0 x"]);
    let received = Received::of(&solo.end.data, Local(1));
    assert_eq!(received, Received::default());
}

/// RID-1: they take the next one, like a request.
#[rstest]
fn the_ids_of_our_updates(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let last_id = |pair: &mut Pair, id, message| {
        pair.control(Client, id, message).unwrap();
        let context = StreamContext::Request {
            request: FrameType::Subscribe,
            update: true,
        };
        let data = pair.last_written(Client);
        let (raw, _) = crate::framer::parse_raw_frame(&mut Cursor::new(&data)).unwrap();
        match crate::framer::parse_frame(version, context, &raw).unwrap() {
            Frame::RequestUpdate { request_id, .. } | Frame::Subscribe { request_id, .. } => {
                pair.run(&mut Choices::default());
                request_id
            }
            frame => panic!("{frame:?}"),
        }
    };
    let message = update(Local(0), true);
    assert_eq!(last_id(&mut pair, Local(1), message), 2);
    assert_eq!(last_id(&mut pair, Local(2), subscribe_to("z")), 4);
}

/// Only a SUBSCRIBE may ask for a new group without knowing the track (9.20.19).
#[rstest]
#[case::dynamic(Some(1), None, true)]
#[case::not_dynamic(Some(0), None, false)]
#[case::not_there(None, None, false)]
#[case::nobody_knows(Some(0), Some(false), true)]
fn a_new_group(
    #[values(Draft18, Draft22)] version: Version,
    #[case] dynamic_groups: Option<u64>,
    #[case] include_properties: Option<bool>,
    #[case] is_allowed: bool,
) {
    let properties = dynamic_groups.map(|value| {
        let value = PropertyValue::Integer(value);
        encode_properties([(property::DYNAMIC_GROUPS, value)]).unwrap()
    });
    let properties = properties.unwrap_or_default();
    let params = RequestUpdateParameters::default().with_new_group_request(4);

    let mut pair = Pair::connected(version, Options::default());
    let mut subscribe = SubscribeRequest::new(track("a"));
    subscribe.params.new_group_request = Some(3);
    subscribe.params.include_properties = include_properties;
    pair.control(Client, Local(0), Message::Subscribe(subscribe))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = SubscribeOk::default().with_extensions(properties.clone());
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    pair.run(&mut Choices::default());
    let update = Message::RequestUpdate(RequestUpdate::new(Local(0), params));
    let result = pair.control(Client, Local(1), update);
    assert_eq!(result.is_ok(), is_allowed, "{result:?}");

    if include_properties.is_none() {
        let publish = PublishRequest::new(track("b")).with_extensions(properties);
        pair.control(Server, Local(0), Message::Publish(publish))
            .unwrap();
        pair.run(&mut Choices::default());
        let ok = PublishOk::default()
            .with_params(PublishOkParameters::default().with_new_group_request(4));
        let result = pair.control(Client, Peer(0), Message::PublishOk(ok));
        assert_eq!(result.is_ok(), is_allowed, "{result:?}");
    }
}
