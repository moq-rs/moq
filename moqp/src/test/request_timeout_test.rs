//! How long a request may take to arrive.

use std::time::Duration;

use rstest::rstest;
use sansio::Protocol;

use super::event_limit_test::subscribe;
use super::moq_session_test_common::*;
use crate::code::SessionCloseErrorCode;
use crate::message::{ControlMessage, Setup, SubscribeRequest};
use crate::settings::MoQSettings;
use crate::transport::{StreamId, TransportAction, TransportInput, TransportType};
use crate::{Command, Event, RequestId, Role, Version};

use Role::{Client, Server};
use Version::{Draft18, Draft22};

const TIMEOUT: Duration = Duration::from_secs(30);
const ALMOST: Duration = TIMEOUT.saturating_sub(Duration::from_millis(1));
const MOMENT: Duration = Duration::from_millis(1);

fn stream(index: u64) -> StreamId {
    StreamId::Peer(4 * index + 1)
}

/// Both halves end, without an answer.
fn is_given_up(solo: &mut Solo, stream_id: StreamId) -> bool {
    let code = CANCELLED;
    let actions = solo.take_actions();
    let is_given_up = actions.contains(&TransportAction::ResetStream { stream_id, code });
    let stop = TransportAction::StopSending { stream_id, code };
    assert_eq!(actions.contains(&stop), is_given_up);
    is_given_up
}

/// `sent`: so much of the request arrives. Each piece more does not give the peer more time.
#[rstest]
fn a_request_that_never_becomes_complete(
    #[values(Draft18, Draft22)] version: Version,
    #[values(0, 1, 5)] sent: usize,
) {
    let mut server = Solo::connected(version, Server);
    let (id, other) = (stream(0), stream(1));
    let request = raw_subscribe(version, 0);
    server.input(TransportInput::NewBidiStream { stream_id: id });
    for piece in request[..sent].chunks(1) {
        server.data(id, piece, false);
        server.wait(ONE_SECOND);
    }
    server.wait(ALMOST - ONE_SECOND * sent as u32);
    assert!(!is_given_up(&mut server, id));
    server.wait(MOMENT);
    assert!(is_given_up(&mut server, id));

    // What was on its way does not matter any more, and the session goes on.
    server.data(id, &request[sent..], true);
    server.bidi(other, &request, false);
    server.assert_open();
    let requests = server.end.events.iter();
    let requests = requests.filter(|event| matches!(event, Event::Control { .. }));
    assert_eq!(requests.count(), 1);
    server.wait(TIMEOUT);
    assert!(!is_given_up(&mut server, other), "it is complete");
}

#[rstest]
fn a_request_in_time(#[values(Draft18, Draft22)] version: Version) {
    let mut server = Solo::connected(version, Server);
    let request = raw_subscribe(version, 0);
    server.bidi(stream(0), &request[..4], false);
    server.wait(ALMOST);
    server.data(stream(0), &request[4..], false);
    assert_eq!(server.end.open().len(), 1);
    server.wait(TIMEOUT);
    assert!(!is_given_up(&mut server, stream(0)));
}

/// The peer gives it up first, in one of the two ways. Nothing happens later.
#[rstest]
fn a_request_that_is_gone(#[values(false, true)] is_reset: bool) {
    let mut server = Solo::connected(Draft22, Server);
    let (stream_id, code) = (stream(0), CANCELLED);
    server.bidi(stream_id, &raw_subscribe(Draft22, 0)[..4], false);
    server.input(if is_reset {
        TransportInput::ResetStream { stream_id, code }
    } else {
        TransportInput::StopSending { stream_id, code }
    });
    server.take_actions();
    assert_eq!(server.end.session.poll_timeout(), None);
    server.wait(TIMEOUT);
    assert_eq!(server.take_actions(), []);
}

/// Before the setup, there is another timeout. This one begins after it.
#[test]
fn a_request_before_the_setup() {
    let settings = MoQSettings::default().with_setup_timeout(TIMEOUT * 2);
    let quic = TransportType::Quic;
    let mut server = Solo::with(Draft22, Server, quic, Setup::default(), settings).unwrap();
    server.bidi(stream(0), &raw_subscribe(Draft22, 0)[..4], false);
    server.wait(TIMEOUT);
    assert!(!is_given_up(&mut server, stream(0)));
    server.uni(CONTROL, &setup(Draft22, Setup::default()), false);
    server.wait(ALMOST);
    assert!(!is_given_up(&mut server, stream(0)));
    server.wait(MOMENT);
    assert!(is_given_up(&mut server, stream(0)));
    server.assert_open();
}

/// The application is behind with its events, so we do not read the request. That is not the
/// fault of the peer, which gets all of its time again afterwards.
#[rstest]
fn a_request_that_waits_for_the_application(#[values(Draft18, Draft22)] version: Version) {
    let mut server = Solo::connected(version, Server);
    server.end.session.set_max_events(1);
    server.set_takes_events(false);
    server.bidi(stream(0), &raw_subscribe(version, 0), false);
    let request = raw_subscribe(version, 2);
    server.bidi(stream(1), &request[..4], false);
    server.wait(TIMEOUT * 3);
    assert!(!is_given_up(&mut server, stream(1)));

    server.set_takes_events(true);
    server.wait(ALMOST);
    assert!(!is_given_up(&mut server, stream(1)));
    server.wait(MOMENT);
    assert!(is_given_up(&mut server, stream(1)));
    assert_eq!(server.end.open().len(), 1);
    server.assert_open();
}

/// A part of the request is there, and some of the time has passed. Then the application gets behind,
/// and more comes, which has to wait. Afterwards, all of the time begins again.
#[rstest]
fn a_request_that_is_interrupted(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_completed: bool,
) {
    let mut server = Solo::connected(version, Server);
    server.end.session.set_max_events(1);
    let request = subscribe(version, 0);
    server.bidi(stream(0), &request[..3], false);
    server.wait(ALMOST);
    server.set_takes_events(false);
    server.bidi(stream(1), &subscribe(version, 1), false);
    server.data(stream(0), &request[3..5], false);
    server.wait(TIMEOUT * 3);
    assert!(!is_given_up(&mut server, stream(0)));
    assert_eq!(server.end.session.poll_timeout(), None);

    server.set_takes_events(true);
    server.wait(ALMOST);
    assert!(!is_given_up(&mut server, stream(0)));
    if is_completed {
        server.data(stream(0), &request[5..], false);
    }
    server.wait(MOMENT);
    assert_eq!(is_given_up(&mut server, stream(0)), !is_completed);
    let open = 1 + usize::from(is_completed);
    assert_eq!(server.end.open().len(), open);
    server.assert_open();
}

/// If nothing comes in the meantime, the peer alone is slow, and the time goes on.
#[rstest]
fn a_request_that_just_stops(#[values(Draft18, Draft22)] version: Version) {
    let mut server = Solo::connected(version, Server);
    server.end.session.set_max_events(1);
    server.bidi(stream(0), &raw_subscribe(version, 0)[..3], false);
    server.set_takes_events(false);
    server.bidi(stream(1), &raw_subscribe(version, 2), false);
    server.wait(ALMOST);
    assert!(!is_given_up(&mut server, stream(0)));
    server.wait(MOMENT);
    assert!(is_given_up(&mut server, stream(0)));
    server.assert_open();
}

/// A session that ends after its last request does not wait for one that never comes.
#[test]
fn the_end_does_not_wait_for_it() {
    let mut server = Solo::connected(Draft22, Server);
    server.bidi(stream(0), &[], false);
    server.command(Command::Drain).unwrap();
    server.wait(ALMOST);
    server.assert_open();
    server.wait(MOMENT);
    server.wait(ONE_SECOND * 2);
    assert_eq!(server.closed_with(), SessionCloseErrorCode::NO_ERROR);
}

/// A peer that opens many streams, and sends nothing on them, does not keep them.
#[test]
fn streams_come_back() {
    let mut server = Solo::connected(Draft22, Server);
    for round in 0..3 {
        let streams = (0..100).map(|index| stream(100 * round + index));
        for stream_id in streams.clone() {
            server.input(TransportInput::NewBidiStream { stream_id });
        }
        assert!(server.end.session.poll_timeout().is_some());
        server.wait(TIMEOUT);
        let actions = server.take_actions();
        for stream_id in streams {
            let code = CANCELLED;
            assert!(actions.contains(&TransportAction::ResetStream { stream_id, code }));
        }
        assert_eq!(server.end.session.poll_timeout(), None);
    }
    server.assert_open();
}

/// The peer hears that its request has failed, which a slow network can cause too.
#[test]
fn the_other_side() {
    let mut client = Solo::connected(Draft22, Client);
    client.give_credit();
    let subscribe = ControlMessage::Subscribe(SubscribeRequest::new(track("a")));
    client.control(RequestId::Local(0), subscribe).unwrap();
    let created = client.actions.iter().find_map(|action| match action {
        TransportAction::CreateBidiStream { stream_id, .. } => Some(*stream_id),
        _ => None,
    });
    let (stream_id, code) = (created.unwrap(), CANCELLED);
    client.input(TransportInput::StopSending { stream_id, code });
    client.input(TransportInput::ResetStream { stream_id, code });
    client.assert_open();
    let is_error = |event: &&Event| {
        let message = match event {
            Event::Control { message, .. } => message,
            _ => return false,
        };
        matches!(message, ControlMessage::RequestError(_))
    };
    assert_eq!(client.end.events.iter().filter(is_error).count(), 1);
}
