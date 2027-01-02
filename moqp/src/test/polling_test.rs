//! The output of a session by request, instead of in order.

use std::time::Duration;

use bytes::Bytes;
use rstest::rstest;
use sansio::Protocol;

use super::moq_session_test_common::*;
use crate::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use crate::framer::{Frame, FrameType};
use crate::message::{ControlMessage, Goaway, PublishOk, RequestUpdate, RequestUpdateOk, Setup};
use crate::parameter::RequestUpdateParameters;
use crate::transport::{StreamId, TransportInput};
use crate::{Command, Event, MoQSession, Ready, RequestId, Role, Timed, Version};

use ControlMessage as Message;
use Role::{Client, Server};
use Version::{Draft18, Draft22};

const OURS: RequestId = RequestId::Local(0);
const THEIRS: RequestId = RequestId::Peer(0);
const UPDATE: RequestId = RequestId::Local(8);

fn all_ready(session: &mut MoQSession) -> Vec<Ready> {
    std::iter::from_fn(|| session.poll_ready()).collect()
}

/// Everything goes to the server, and nobody takes anything from it.
fn unread_server(version: Version) -> (Solo, StreamId) {
    let mut server = Solo::connected(version, Server);
    while server.end.session.poll_event().is_some() {}
    assert_eq!(all_ready(&mut server.end.session), []);
    (server, StreamId::Peer(100))
}

fn input(server: &mut Solo, input: TransportInput) {
    let input = Timed::new(server.now, input);
    server.end.session.handle_read(input).unwrap();
}

fn feed(server: &mut Solo, stream_id: StreamId, data: Bytes) {
    let data = TransportInput::StreamData {
        stream_id,
        data,
        fin: false,
    };
    input(server, data);
}

/// The peer opens this stream with a request.
fn request(server: &mut Solo, stream_id: StreamId, data: Bytes) {
    input(server, TransportInput::NewBidiStream { stream_id });
    feed(server, stream_id, data);
}

fn reset(server: &mut Solo, stream_id: StreamId) {
    let code = ResetStreamErrorCode::CANCELLED;
    input(server, TransportInput::ResetStream { stream_id, code });
}

fn answer(server: &mut Solo, message: Message) {
    let command = Command::Control {
        request_id: THEIRS,
        message,
    };
    let command = Timed::new(server.now, command);
    server.end.session.handle_event(command).unwrap();
}

/// Each kind of output is reported once, when it gets its first item.
#[rstest]
fn what_is_ready_is_reported_once(#[values(Draft18, Draft22)] version: Version) {
    let (mut server, stream) = unread_server(version);
    request(&mut server, stream, raw_publish(version, 0, 5));
    input(&mut server, raw_datagram(5, 0, 0, "text"));
    let session = &mut server.end.session;
    assert_eq!(all_ready(session), [Ready::Request]);
    let opening = session.poll_request().unwrap().message;
    assert!(matches!(
        opening,
        Event::Control {
            request_id: THEIRS,
            ..
        }
    ));
    assert_eq!(all_ready(session), []);
    answer(&mut server, Message::PublishOk(PublishOk::default()));
    for id in 1..3 {
        input(&mut server, raw_datagram(5, 0, id, "text"));
    }
    let goaway = Frame::Goaway {
        goaway: Goaway::default(),
        request_id: None,
    };
    let goaway = encoded_on(version, FrameType::Publish, false, goaway);
    feed(&mut server, stream, goaway);

    let session = &mut server.end.session;
    let all = [Ready::Signal(THEIRS), Ready::Data(THEIRS)];
    assert_eq!(all_ready(session), all);
    assert_eq!(session.poll_request(), None);
    assert!(session.poll_request_event(THEIRS).is_some());
    assert!(session.poll_request_data(THEIRS).is_some());
    // It was not empty in between, so nothing is new.
    input(&mut server, raw_datagram(5, 0, 3, "text"));
    let session = &mut server.end.session;
    assert_eq!(all_ready(session), []);
    while session.poll_request_data(THEIRS).is_some() {}
    input(&mut server, raw_datagram(5, 0, 4, "text"));
    let session = &mut server.end.session;
    assert_eq!(all_ready(session), [Ready::Data(THEIRS)]);
}

/// A request that has come and gone costs nothing.
#[rstest]
fn a_request_that_is_over_does_not_come(#[values(Draft18, Draft22)] version: Version) {
    let (mut server, _) = unread_server(version);
    for id in 0..3 {
        let stream = StreamId::Peer(100 + 4 * id);
        request(&mut server, stream, raw_publish(version, 2 * id, 5 + id));
        if id != 1 {
            reset(&mut server, stream);
        }
    }
    let session = &mut server.end.session;
    assert_eq!(all_ready(session), [Ready::Request]);
    let only = session.poll_request().unwrap().message;
    assert!(matches!(
        only,
        Event::Control {
            request_id: RequestId::Peer(1),
            ..
        }
    ));
    assert_eq!(session.poll_request(), None);
    assert_eq!(all_ready(session), []);
    session.check_counters();
    assert_eq!(session.poll_event(), None);
}

/// The answer to an update belongs to its request, and has the name of the update.
#[rstest]
fn an_answer_to_an_update_belongs_to_its_request(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let update = RequestUpdate::new(OURS, RequestUpdateParameters::default());
    pair.control(Client, UPDATE, Message::RequestUpdate(update))
        .unwrap();
    let mut choices = Choices::default();
    pair.end(Client).take_by_request(Choices::random(1));
    pair.end(Server).take_by_request(Choices::random(2));
    pair.run(&mut choices);
    let answer = Message::RequestUpdateOk(RequestUpdateOk::default());
    let asked = RequestId::Peer(1);
    pair.control(Server, asked, answer.clone()).unwrap();
    pair.take_events(Client);
    pair.run(&mut choices);
    assert_eq!(pair.take_events(Client), [control(UPDATE, answer)]);
    pair.end(Client).session.check_counters();
}

/// Nobody can answer them, so nobody has to see them, and they do not stay in the queue.
#[rstest]
fn updates_end_with_their_request(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_polled: bool,
) {
    let (mut server, stream) = unread_server(version);
    request(&mut server, stream, raw_subscribe(version, 0));
    let session = &mut server.end.session;
    assert!(session.poll_request().is_some());
    answer(&mut server, subscribe_ok());
    for id in 1..4 {
        let params = RequestUpdateParameters::default();
        let update = Frame::RequestUpdate {
            request_id: 2 * id,
            params,
        };
        feed(
            &mut server,
            stream,
            encoded_on(version, FrameType::Subscribe, false, update),
        );
    }
    let session = &mut server.end.session;
    if is_polled {
        assert_eq!(all_ready(session), [Ready::Update(THEIRS)]);
        assert!(session.poll_request_update(THEIRS).is_some());
    }
    reset(&mut server, stream);
    let session = &mut server.end.session;
    assert_eq!(all_ready(session), [Ready::Signal(THEIRS)]);
    assert_eq!(session.poll_request_update(THEIRS), None);
    let cancel = session.poll_request_event(THEIRS).unwrap().message;
    assert!(matches!(
        cancel,
        Event::Cancel {
            request_id: THEIRS,
            ..
        }
    ));
    assert_eq!(session.leftovers(), []);
}

/// What was thrown away is gone from both ways of polling, with its bytes.
#[rstest]
fn nothing_is_left_of_what_was_discarded(#[values(Draft18, Draft22)] version: Version) {
    let (mut server, stream) = unread_server(version);
    request(&mut server, stream, raw_publish(version, 0, 5));
    assert!(server.end.session.poll_request().is_some());
    answer(&mut server, Message::PublishOk(PublishOk::default()));
    input(&mut server, raw_datagram(5, 0, 0, "text"));
    let session = &mut server.end.session;
    assert!(session.buffered_bytes().1 > 0);
    session.discard(THEIRS);
    assert_eq!(session.buffered_bytes(), (0, 0));
    assert_eq!(all_ready(session), []);
    assert_eq!(session.poll_event(), None);
    assert_eq!(session.poll_read(), None);
    session.check_counters();
}

/// The end is known at once, and what waits can still be taken.
#[rstest]
fn the_end_does_not_wait_for_readers(#[values(Draft18, Draft22)] version: Version) {
    let (mut server, stream) = unread_server(version);
    assert_eq!(server.end.session.peer_setup(), Some(&Setup::default()));
    request(&mut server, stream, raw_publish(version, 0, 5));
    let session = &mut server.end.session;
    assert!(session.poll_request().is_some());
    answer(&mut server, Message::PublishOk(PublishOk::default()));
    input(&mut server, raw_datagram(5, 0, 0, "text"));
    let session = &mut server.end.session;
    assert_eq!(session.closed(), None);
    session.close(server.now + Duration::from_secs(1)).unwrap();
    let closed = Event::Closed {
        code: SessionCloseErrorCode::NO_ERROR,
        by_peer: false,
    };
    assert_eq!(session.closed(), Some(closed.clone()));
    assert!(session.has_actions());
    while session.poll_write().is_some() {}
    assert!(!session.has_actions());
    // First the datagram, then the end of the subscription.
    let data = std::iter::from_fn(|| session.poll_request_data(THEIRS));
    assert_eq!(data.count(), 2);
    assert_eq!(session.closed(), Some(closed));
}
