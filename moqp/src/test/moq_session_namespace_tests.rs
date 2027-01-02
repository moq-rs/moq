//! PUBLISH_NAMESPACE, SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS, and what their publishers report.

use bytes::Bytes;
use rstest::rstest;

use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{
    ControlMessage, Goaway, Namespace, NamespaceDone, PublishBlocked, PublishNamespace,
    PublishNamespaceOk, PublishOk, PublishRequest, Redirect, RequestError, RequestUpdate,
    RequestUpdateOk, SubscribeNamespace, SubscribeNamespaceOk, SubscribeRequest, SubscribeTracks,
    SubscribeTracksOk,
};
use crate::object::TrackItem;
use crate::parameter::{PublishParameters, RequestUpdateParameters, SubscribeTracksParameters};
use crate::session::request_stream::MAX_UNWRITTEN_REQUEST_BYTES;
use crate::stats::MoQStatsEvent;
use crate::track::{FullTrackName, TrackNamespace};
use crate::transport::{FlowControlState, StreamId, TransportAction, TransportInput};
use crate::{Command, Error, Event, RequestId, Role, Version};

use ControlMessage as Message;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

/// `"a/b"` has two fields, and `""` has none.
fn namespace(text: &str) -> TrackNamespace {
    let fields = text.split('/').filter(|field| !field.is_empty());
    TrackNamespace::new(fields.map(str::to_owned))
}

fn publish_namespace(text: &str) -> Message {
    Message::PublishNamespace(PublishNamespace::new(namespace(text)))
}

fn subscribe_namespace(prefix: &str) -> Message {
    Message::SubscribeNamespace(SubscribeNamespace::new(namespace(prefix)))
}

fn subscribe_tracks(prefix: &str) -> Message {
    Message::SubscribeTracks(SubscribeTracks::new(namespace(prefix)))
}

fn reported(suffix: &str) -> Message {
    Message::Namespace(Namespace::new(namespace(suffix)))
}

fn done(suffix: &str) -> Message {
    Message::NamespaceDone(NamespaceDone::new(namespace(suffix)))
}

fn blocked(suffix: &str, name: &'static str) -> Message {
    Message::PublishBlocked(PublishBlocked::new(namespace(suffix), name))
}

fn cancelled(request_id: RequestId, code: Option<ResetStreamErrorCode>) -> Event {
    Event::Cancel { request_id, code }
}

fn new_prefix(existing: RequestId, prefix: &str) -> Message {
    let params = RequestUpdateParameters::default().with_track_namespace_prefix(namespace(prefix));
    Message::RequestUpdate(RequestUpdate::new(existing, params))
}

fn update_ok() -> Message {
    Message::RequestUpdateOk(RequestUpdateOk::default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum About {
    Publish,
    Namespaces,
    Tracks,
}

use About::{Namespaces, Publish, Tracks};

impl About {
    fn request(self, text: &str) -> Message {
        match self {
            Publish => publish_namespace(text),
            Namespaces => subscribe_namespace(text),
            Tracks => subscribe_tracks(text),
        }
    }

    fn ok(self) -> Message {
        match self {
            Publish => Message::PublishNamespaceOk(PublishNamespaceOk::default()),
            Namespaces => Message::SubscribeNamespaceOk(SubscribeNamespaceOk::default()),
            Tracks => Message::SubscribeTracksOk(SubscribeTracksOk::default()),
        }
    }

    fn frame_type(self) -> FrameType {
        match self {
            Publish => FrameType::PublishNamespace,
            Namespaces => FrameType::SubscribeNamespace,
            Tracks => FrameType::SubscribeTracks,
        }
    }

    /// As the peer sends it.
    fn raw(self, version: Version, request_id: u64, text: &str) -> Bytes {
        let frame = match self.request(text) {
            Message::PublishNamespace(publish_namespace) => Frame::PublishNamespace {
                request_id,
                publish_namespace,
            },
            Message::SubscribeNamespace(subscribe_namespace) => Frame::SubscribeNamespace {
                request_id,
                subscribe_namespace,
            },
            Message::SubscribeTracks(subscribe_tracks) => Frame::SubscribeTracks {
                request_id,
                subscribe_tracks,
            },
            message => panic!("{message:?}"),
        };
        encoded(version, frame)
    }
}

/// The client has asked and the server has accepted: `Local(0)` and `Peer(0)`.
fn accepted(version: Version, about: About, text: &str) -> Pair {
    accepted_with(version, about, text, Options::default())
}

fn accepted_with(version: Version, about: About, text: &str, options: Options) -> Pair {
    let mut pair = Pair::connected(version, options);
    pair.control(Client, Local(0), about.request(text)).unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(0), about.ok()).unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Server);
    assert_eq!(events, [control(Peer(0), about.request(text))]);
    let events = pair.take_events(Client);
    assert_eq!(events, [control(Local(0), about.ok())]);
    pair
}

/// We are the server, and the test has asked on stream 1.
fn serving(version: Version, about: About, text: &str) -> Solo {
    let mut solo = Solo::connected(version, Server);
    solo.bidi(StreamId::Peer(1), &about.raw(version, 0, text), false);
    solo.control(Peer(0), about.ok()).unwrap();
    solo.end.events.clear();
    solo
}

/// We are the client, and the test is the server. Returns the stream of our request.
fn asking(version: Version, about: About, text: &str, is_accepted: bool) -> (Solo, StreamId) {
    let mut solo = Solo::connected(version, Client);
    solo.give_credit();
    solo.take_actions();
    solo.end.events.clear();
    solo.control(Local(0), about.request(text)).unwrap();
    let stream_id = created(&solo.actions);
    if is_accepted {
        let ok = match about {
            Publish => Frame::PublishNamespaceOk(PublishNamespaceOk::default()),
            Namespaces => Frame::SubscribeNamespaceOk(SubscribeNamespaceOk::default()),
            Tracks => Frame::SubscribeTracksOk(SubscribeTracksOk::default()),
        };
        solo.data(stream_id, &answer(version, about, ok), false);
        solo.end.events.clear();
    }
    solo.take_actions();
    (solo, stream_id)
}

fn answer(version: Version, about: About, frame: Frame) -> Bytes {
    encoded_on(version, about.frame_type(), false, frame)
}

// ---------------------------------------------------------------------------
// The request, its answer and its end

#[rstest]
fn a_request_in_every_order(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] who: Role,
    #[values(Publish, Namespaces, Tracks)] about: About,
    #[values(true, false)] accept: bool,
) {
    for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(who, Local(0), about.request("a/b")).unwrap();
        pair.run(choices);
        let events = pair.take_events(other(who));
        assert_eq!(events, [control(Peer(0), about.request("a/b"))]);
        let answer = if accept {
            about.ok()
        } else {
            refused(RequestErrorCode::UNAUTHORIZED)
        };
        pair.control(other(who), Peer(0), answer.clone()).unwrap();
        // One answer.
        assert!(pair.control(other(who), Peer(0), answer.clone()).is_err());
        pair.run(choices);
        assert_eq!(pair.take_events(who), [control(Local(0), answer)]);
        if accept {
            assert_eq!(pair.end(who).open().len(), 1);
            pair.cancel(who, Local(0)).unwrap();
            assert_eq!(pair.cancel(who, Local(0)), Err(Error::UnknownId));
            pair.run(choices);
            let events = pair.take_events(other(who));
            assert_eq!(events, [cancelled(Peer(0), Some(CANCELLED))]);
        }
        assert_eq!(pair.take_events(who), []);
        assert_eq!(pair.take_events(other(who)), []);
        pair.assert_clean();
    });
}

/// A FIN is the end in good order, and a reset is not. The other side can tell them apart.
#[rstest]
fn whoever_serves_it_ends_it(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
    #[values(None, Some(ResetStreamErrorCode::GOING_AWAY))] code: Option<ResetStreamErrorCode>,
) {
    for_every_order(|choices| {
        let mut pair = accepted(version, about, "a");
        if about == Namespaces {
            pair.control(Server, Peer(0), reported("b")).unwrap();
        }
        let request_id = Peer(0);
        let end = Command::Cancel { request_id, code };
        pair.command(Server, end.clone()).unwrap();
        assert_eq!(pair.command(Server, end), Err(Error::UnknownId));
        pair.run(choices);
        // With a FIN, everything arrives. The core does not repeat what has gone with it.
        let mut events = pair.take_events(Client);
        assert_eq!(events.pop(), Some(cancelled(Local(0), code)));
        if about == Namespaces && code.is_none() {
            assert_eq!(events, [control(Local(0), reported("b"))]);
        }
        assert_eq!(pair.take_events(Server), []);
        pair.assert_clean();
    });
}

/// Only who serves an accepted request about namespaces ends it without a code.
#[rstest]
fn an_end_without_a_code(#[values(Draft18, Draft22)] version: Version) {
    let end = |request_id| Command::Cancel {
        request_id,
        code: None,
    };
    for about in [Publish, Namespaces, Tracks] {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(Client, Local(0), about.request("a")).unwrap();
        pair.run(&mut Choices::default());
        let result = pair.command(Server, end(Peer(0)));
        assert!(is_api_error(&result.unwrap_err()), "it has no answer yet");
        pair.control(Server, Peer(0), about.ok()).unwrap();
        // The OK is on its way, and the end follows it.
        let result = pair.command(Client, end(Local(0)));
        assert!(is_api_error(&result.unwrap_err()));
        pair.command(Server, end(Peer(0))).unwrap();
        pair.run(&mut Choices::default());
        let events = pair.take_events(Client);
        let expected = [control(Local(0), about.ok()), cancelled(Local(0), None)];
        assert_eq!(events, expected);
        pair.assert_clean();
    }
    let mut pair = Pair::subscribed(version, Options::default());
    for (role, request_id) in [(Client, Local(0)), (Server, Peer(0))] {
        let result = pair.command(role, end(request_id));
        assert!(is_api_error(&result.unwrap_err()));
    }
    assert_eq!(pair.command(Client, end(Local(9))), Err(Error::UnknownId));
}

/// Both sides may end it at any time, also before the OK is written or has arrived.
#[rstest]
fn ends_that_cross(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
    #[values(None, Some(CANCELLED))] code: Option<ResetStreamErrorCode>,
) {
    for_random_orders(300, |choices| {
        let options = Options {
            bidi_credit: [choices.next(2) as u64, 0],
            ..Options::default()
        };
        let mut pair = Pair::connected(version, options);
        pair.split = choices.next(4);
        pair.control(Client, Local(0), about.request("a")).unwrap();
        let some_steps = |pair: &mut Pair, choices: &mut Choices| {
            for _ in 0..choices.next(6) {
                pair.step(choices);
            }
        };
        some_steps(&mut pair, choices);
        if pair.control(Server, Peer(0), about.ok()).is_ok() && about == Namespaces {
            pair.control(Server, Peer(0), reported("b")).unwrap();
        }
        some_steps(&mut pair, choices);
        for role in [ROLES[choices.next(2)], Client, Server] {
            let (request_id, code) = match role {
                Client => (Local(0), Some(CANCELLED)),
                Server => (Peer(0), code),
            };
            // An error: it has ended, or has not arrived.
            let _ = pair.command(role, Command::Cancel { request_id, code });
            some_steps(&mut pair, choices);
        }
        pair.give_bidi_credit(Client, 1);
        pair.run(choices);
        // It may have come after the server wanted to end it.
        let _ = pair.cancel(Server, Peer(0));
        pair.run(choices);
        // `Invariants` has checked that each side has got one end.
        pair.assert_clean();
    });
}

/// 6.1 of draft 18: the FIN of whoever has asked cancels it. At 22 it only says that no updates
/// will come, and so it does for a PUBLISH_NAMESPACE.
#[rstest]
fn a_fin_of_the_requester(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
    #[values("with the request", "before the answer", "after the answer")] when: &str,
) {
    let mut solo = Solo::connected(version, Server);
    solo.end.events.clear();
    let stream_id = StreamId::Peer(1);
    let data = about.raw(version, 0, "a");
    solo.bidi(stream_id, &data, when == "with the request");
    if when == "before the answer" {
        solo.data(stream_id, &[], true);
    }
    let result = solo.control(Peer(0), about.ok());
    if when == "after the answer" {
        solo.data(stream_id, &[], true);
    }
    let mut expected = vec![control(Peer(0), about.request("a"))];
    let is_cancel = version == Draft18 && about != Publish;
    if is_cancel {
        expected.push(cancelled(Peer(0), None));
    }
    assert_eq!(solo.end.events, expected);
    if !is_cancel {
        result.unwrap();
        assert!(!solo.written(stream_id).1);
        let end = Command::Cancel {
            request_id: Peer(0),
            code: None,
        };
        solo.command(end).unwrap();
        assert!(solo.written(stream_id).1);
    } else if when == "after the answer" {
        result.unwrap();
        assert!(solo.written(stream_id).1, "our half has to end too");
    } else {
        assert_eq!(result, Err(Error::UnknownId));
        let reset = TransportAction::ResetStream {
            stream_id,
            code: CANCELLED,
        };
        assert!(solo.actions.contains(&reset));
    }
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// STOP_SENDING alone is enough to cancel, as the draft says. Whoever serves a request also has
/// to end its own half, so there it is not.
#[rstest]
fn stop_sending(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
) {
    let mut solo = serving(version, about, "a");
    solo.input(TransportInput::StopSending {
        stream_id: StreamId::Peer(1),
        code: CANCELLED,
    });
    assert_eq!(solo.end.events, [cancelled(Peer(0), Some(CANCELLED))]);
    assert_eq!(solo.end.session.leftovers(), []);

    let (mut solo, stream_id) = asking(version, about, "a", true);
    let code = ResetStreamErrorCode::GOING_AWAY;
    solo.input(TransportInput::StopSending { stream_id, code });
    assert_eq!(solo.end.events, []);
    solo.input(TransportInput::ResetStream { stream_id, code });
    assert_eq!(solo.end.events, [cancelled(Local(0), Some(code))]);
    assert_eq!(solo.end.session.leftovers(), []);
}

/// An answer has to come first (4.2, 3.6). A stream that ends without one has failed.
#[rstest]
fn no_answer(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
    #[values(true, false)] fin: bool,
) {
    let (mut solo, stream_id) = asking(version, about, "a", false);
    if fin {
        solo.data(stream_id, &[], true);
    } else {
        let code = ResetStreamErrorCode::EXCESSIVE_LOAD;
        solo.input(TransportInput::ResetStream { stream_id, code });
    }
    let code = rejected_with(&solo.end.events, Local(0));
    let expected = if fin {
        RequestErrorCode::INTERNAL_ERROR
    } else {
        RequestErrorCode::EXCESSIVE_LOAD
    };
    assert_eq!(code, expected);
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// They count as open requests when the session ends.
#[rstest]
fn the_end_of_the_session(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
    #[values(true, false)] drain: bool,
) {
    let mut pair = accepted(version, about, "a");
    if drain {
        pair.command(Client, Command::Drain).unwrap();
        pair.run(&mut Choices::default());
        assert_eq!(pair.end(Client).closed(), None, "it is still open");
        pair.cancel(Client, Local(0)).unwrap();
        pair.run(&mut Choices::default());
        assert_eq!(pair.end(Client).closed(), Some((Code::NO_ERROR, false)));
    } else {
        let close = Command::Close {
            code: Code::NO_ERROR,
            reason: String::new(),
        };
        pair.command(Server, close).unwrap();
        pair.run(&mut Choices::default());
        let code = Some(ResetStreamErrorCode::SESSION_CLOSED);
        assert_eq!(pair.take_events(Client)[0], cancelled(Local(0), code));
        assert_eq!(pair.take_events(Server)[0], cancelled(Peer(0), code));
    }
}

#[rstest]
fn a_goaway_for_one_of_them(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
) {
    let mut pair = accepted(version, about, "a");
    let message = Message::Goaway(Goaway::new("moqt://other/", Some(ONE_SECOND)));
    pair.control(Server, Peer(0), message.clone()).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Client), [control(Local(0), message)]);
    pair.wait(ONE_SECOND);
    pair.run(&mut Choices::default());
    let code = Some(ResetStreamErrorCode::GOING_AWAY);
    assert_eq!(pair.take_events(Client), [cancelled(Local(0), code)]);
    assert_eq!(pair.take_events(Server), [cancelled(Peer(0), code)]);
    pair.assert_clean();
}

// ---------------------------------------------------------------------------
// NAMESPACE, NAMESPACE_DONE and PUBLISH_SKIPPED

#[rstest]
fn namespaces_come_and_go(#[values(Draft18, Draft22)] version: Version) {
    for_every_order(|choices| {
        let mut pair = accepted(version, Namespaces, "a");
        let messages = [
            reported("b"),
            reported(""), // The prefix itself.
            reported("b/c"),
            done("b"),
            reported("b"),
            done(""),
        ];
        for message in &messages {
            pair.control(Server, Peer(0), message.clone()).unwrap();
        }
        pair.run(choices);
        let expected = messages.map(|message| control(Local(0), message));
        assert_eq!(pair.take_events(Client), expected);
        pair.cancel(Client, Local(0)).unwrap();
        pair.run(choices);
        pair.assert_clean();
    });
}

#[rstest]
fn tracks_that_are_skipped(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = accepted(version, Tracks, "a");
    let messages = [blocked("b", "one"), blocked("", "two")];
    for message in &messages {
        pair.control(Server, Peer(0), message.clone()).unwrap();
    }
    // The others come as requests of their own, and go on when this one has ended.
    let publish = PublishRequest::new(FullTrackName::new(namespace("a/b"), "three"))
        .with_params(PublishParameters::default().with_forward(false));
    let publish = Message::Publish(publish);
    pair.control(Server, Local(0), publish.clone()).unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Client);
    assert_eq!(events.len(), 3);
    for message in messages {
        assert!(events.contains(&control(Local(0), message)));
    }
    assert!(events.contains(&control(Peer(0), publish)));
    pair.cancel(Client, Local(0)).unwrap();
    let ok = Message::PublishOk(PublishOk::default());
    pair.control(Client, Peer(0), ok).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Client).open(), [(Peer(0), Kind::Subscriber)]);
    pair.cancel(Client, Peer(0)).unwrap();
    pair.run(&mut Choices::default());
    pair.assert_clean();
}

/// Only the publisher reports, after its OK, and what fits the request.
#[rstest]
fn reports_that_we_cannot_send(#[values(Draft18, Draft22)] version: Version) {
    let all = || [reported("b"), done("b"), blocked("b", "c")];
    for about in [Publish, Namespaces, Tracks] {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(Client, Local(0), about.request("a")).unwrap();
        pair.run(&mut Choices::default());
        for message in all() {
            for (role, request_id) in [(Client, Local(0)), (Server, Peer(0))] {
                let result = pair.control(role, request_id, message.clone());
                assert!(is_api_error(&result.unwrap_err()), "{message:?}");
            }
        }
        pair.control(Server, Peer(0), about.ok()).unwrap();
        for message in all() {
            let fits = match message {
                Message::Namespace(_) => about == Namespaces,
                Message::NamespaceDone(_) => about == Namespaces,
                _ => about == Tracks,
            };
            let result = pair.control(Server, Peer(0), message.clone());
            assert_eq!(result.is_ok(), fits, "{message:?}: {result:?}");
            let result = pair.control(Client, Local(0), message);
            assert!(is_api_error(&result.unwrap_err()));
        }
        let result = pair.control(Server, Peer(7), reported("b"));
        assert_eq!(result, Err(Error::UnknownId));
        pair.run(&mut Choices::default());
        assert_eq!(pair.end(Client).close, None);
    }
    let mut pair = accepted(version, Namespaces, "a");
    let mut refuse = |message| {
        let result = pair.control(Server, Peer(0), message);
        assert!(is_api_error(&result.unwrap_err()));
    };
    refuse(done("b"));
    refuse(reported(&"x/".repeat(32)));
    refuse(reported(&"x".repeat(4096)));
    pair.control(Server, Peer(0), reported("b")).unwrap();
    // Other implementations close the session for that.
    let result = pair.control(Server, Peer(0), reported("b"));
    assert!(is_api_error(&result.unwrap_err()));
    pair.control(Server, Peer(0), done("b")).unwrap();
    let result = pair.control(Server, Peer(0), done("b"));
    assert!(is_api_error(&result.unwrap_err()));
    pair.control(Server, Peer(0), reported("b")).unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Client);
    let expected = [reported("b"), done("b"), reported("b")];
    assert_eq!(events, expected.map(|message| control(Local(0), message)));

    let mut pair = accepted(version, Tracks, "a");
    let long = PublishBlocked::new(namespace("b"), "x".repeat(4095));
    let result = pair.control(Server, Peer(0), Message::PublishBlocked(long));
    assert!(is_api_error(&result.unwrap_err()));
}

fn frame(message: Message) -> Frame {
    match message {
        Message::Namespace(namespace) => Frame::Namespace(namespace),
        Message::NamespaceDone(done) => Frame::NamespaceDone(done),
        Message::PublishBlocked(blocked) => Frame::PublishBlocked(blocked),
        message => panic!("{message:?}"),
    }
}

#[rstest]
#[case::before_the_ok(Namespaces, false, reported("b"))]
#[case::before_the_ok(Namespaces, false, done("b"))]
#[case::before_the_ok(Tracks, false, blocked("b", "c"))]
#[case::not_reported(Namespaces, true, done("b"))]
#[case::wrong_request(Tracks, true, reported("b"))]
#[case::wrong_request(Publish, true, reported("b"))]
#[case::wrong_request(Namespaces, true, blocked("b", "c"))]
#[case::too_many_fields(Namespaces, true, reported(&"x/".repeat(32)))]
#[case::too_long(Namespaces, true, reported(&"x".repeat(4096)))]
#[case::too_long(Tracks, true, blocked(&"x".repeat(4095), "y"))]
fn reports_that_break_a_rule(
    #[values(Draft18, Draft22)] version: Version,
    #[case] about: About,
    #[case] is_accepted: bool,
    #[case] message: Message,
) {
    let (mut solo, stream_id) = asking(version, about, "a", is_accepted);
    solo.data(stream_id, &answer(version, about, frame(message)), false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

/// Whoever has asked reports nothing.
#[rstest]
fn a_report_of_the_wrong_side(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = serving(version, Namespaces, "a");
    let data = answer(version, Namespaces, frame(reported("b")));
    solo.data(StreamId::Peer(1), &data, false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

/// The drafts do not say what it means, so the application gets it. One NAMESPACE_DONE is enough
/// for both.
#[rstest]
fn a_namespace_that_comes_twice(#[values(Draft18, Draft22)] version: Version) {
    let (mut solo, stream_id) = asking(version, Namespaces, "a", true);
    for message in [reported("b"), reported("b"), done("b")] {
        let data = answer(version, Namespaces, frame(message));
        solo.data(stream_id, &data, false);
    }
    solo.assert_open();
    assert_eq!(solo.end.events.len(), 3);
    let data = answer(version, Namespaces, frame(done("b")));
    solo.data(stream_id, &data, false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

/// The peer cannot fill our memory: only this request ends.
#[rstest]
fn too_many_namespaces(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::default();
    options.settings.max_namespace_bytes = 1000;
    let mut pair = accepted_with(version, Namespaces, "a", options);
    // What is gone does not count.
    for _ in 0..100 {
        pair.control(Server, Peer(0), reported("b")).unwrap();
        pair.run(&mut Choices::default());
        pair.control(Server, Peer(0), done("b")).unwrap();
        pair.run(&mut Choices::default());
    }
    assert_eq!(pair.take_events(Client).len(), 200);
    let mut count = 0;
    while pair.end(Client).open().len() == 1 {
        let suffix = format!("{count}");
        pair.control(Server, Peer(0), reported(&suffix)).unwrap();
        pair.run(&mut Choices::default());
        count += 1;
    }
    assert!((4..20).contains(&count), "{count}");
    let code = Some(ResetStreamErrorCode::EXCESSIVE_LOAD);
    let last = pair.take_events(Client).pop();
    assert_eq!(last, Some(cancelled(Local(0), code)));
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server), [cancelled(Peer(0), code)]);
    pair.assert_clean();
}

/// 4.2.2: neither can a peer that does not read.
#[rstest]
fn reports_that_nobody_reads(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Namespaces, Tracks)] about: About,
) {
    let mut options = Options::default();
    options.settings.max_namespace_bytes = 1000;
    let mut pair = accepted_with(version, about, "a", options);
    pair.window = 100;
    let mut count = 0;
    while pair.end(Server).open().len() == 1 {
        let message = match about {
            Namespaces if count % 2 == 0 => reported("b"),
            Namespaces => done("b"),
            _ => blocked("b", "c"),
        };
        pair.control(Server, Peer(0), message).unwrap();
        count += 1;
    }
    assert!((100..400).contains(&count), "{count}");
    let code = Some(ResetStreamErrorCode::TOO_FAR_BEHIND);
    assert_eq!(pair.take_events(Server), [cancelled(Peer(0), code)]);
    pair.run(&mut Choices::default());
    assert_eq!(
        pair.take_events(Client).pop(),
        Some(cancelled(Local(0), code))
    );
    pair.assert_clean();
}

/// A first list can be long, so the reports have only their own limit. Until they are out, updates
/// of this request wait.
#[rstest]
fn many_reports_at_once(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = serving(version, Namespaces, "a");
    let stream_id = StreamId::Peer(1);
    let waits = |solo: &Solo| solo.end.session.unwritten_request_bytes(stream_id).unwrap();
    let mut count = 0;
    while waits(&solo) <= 2 * MAX_UNWRITTEN_REQUEST_BYTES {
        let suffix = format!("{count}{}", "x".repeat(4_000));
        solo.control(Peer(0), reported(&suffix)).unwrap();
        count += 1;
    }
    let params = RequestUpdateParameters::default();
    let request_id = 2;
    let update = Frame::RequestUpdate { request_id, params };
    let update = encoded_on(version, FrameType::SubscribeNamespace, true, update);
    solo.data(stream_id, &update, false);
    assert_eq!(solo.end.events, []);
    let total = solo.written(stream_id).0.len() as u64;
    solo.input(TransportInput::Written { stream_id, total });
    assert_eq!(solo.end.events.len(), 1);
    solo.assert_open();
}

// ---------------------------------------------------------------------------
// Prefixes that overlap

#[rstest]
#[case("a", "a", true)]
#[case("a", "a/b", true)]
#[case("a/b", "a", true)]
#[case("a/b", "", true)]
#[case("", "a", true)]
#[case("", "", true)]
#[case("a/b", "a/c", false)]
#[case("a", "ab", false)]
#[case("a", "b", false)]
fn prefixes_that_overlap(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Namespaces, Tracks)] about: About,
    #[values(true, false)] is_accepted: bool,
    #[case] first: &str,
    #[case] second: &str,
    #[case] overlaps: bool,
) {
    // We do not send what the peer has to refuse.
    let (mut solo, _) = asking(version, about, first, is_accepted);
    let result = solo.control(Local(1), about.request(second));
    assert_eq!(result.is_err(), overlaps, "{result:?}");
    // The two kinds have nothing to do with each other.
    let kind = if about == Tracks { Namespaces } else { Tracks };
    solo.control(Local(2), kind.request(second)).unwrap();
    // It is free again.
    solo.command(Command::Cancel {
        request_id: Local(0),
        code: Some(CANCELLED),
    })
    .unwrap();
    if overlaps {
        solo.control(Local(1), about.request(second)).unwrap();
    }

    // And we refuse it.
    let mut solo = Solo::connected(version, Server);
    solo.bidi(StreamId::Peer(1), &about.raw(version, 0, first), false);
    if is_accepted {
        solo.control(Peer(0), about.ok()).unwrap();
    }
    solo.bidi(StreamId::Peer(2), &about.raw(version, 2, second), false);
    if overlaps {
        let code = solo.refused_with(StreamId::Peer(2), about.frame_type());
        assert_eq!(code, RequestErrorCode::PREFIX_OVERLAP);
        assert_eq!(solo.end.open().len(), 1);
    } else {
        assert_eq!(solo.end.open().len(), 2);
    }
    // Those that we have sent count for themselves.
    solo.give_credit();
    solo.control(Local(0), about.request(second)).unwrap();
    solo.input(TransportInput::ResetStream {
        stream_id: StreamId::Peer(1),
        code: CANCELLED,
    });
    solo.bidi(StreamId::Peer(3), &about.raw(version, 4, first), false);
    assert!(solo.end.open().contains(&(Peer(2), solo_kind(about))));
    solo.assert_open();
}

fn solo_kind(about: About) -> Kind {
    match about {
        Publish => Kind::PublishNamespace,
        Namespaces => Kind::SubscribeNamespace,
        Tracks => Kind::SubscribeTracks,
    }
}

/// PUBLISH_NAMESPACE has no such rule.
#[rstest]
fn namespaces_that_are_published_may_overlap(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    for (id, text) in (0..).zip(["a", "a/b", "a"]) {
        pair.control(Client, Local(id), publish_namespace(text))
            .unwrap();
    }
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server).len(), 3);
}

// ---------------------------------------------------------------------------
// REQUEST_UPDATE

/// 9.5.2: what follows the answer is relative to the new prefix.
#[rstest]
fn a_new_prefix(#[values(Draft18, Draft22)] version: Version) {
    for_every_order(|choices| {
        let mut pair = accepted(version, Namespaces, "a");
        for suffix in ["b/c", "b/d", "e"] {
            pair.control(Server, Peer(0), reported(suffix)).unwrap();
        }
        pair.run(choices);
        pair.take_events(Client);
        pair.control(Client, Local(1), new_prefix(Local(0), "a/b"))
            .unwrap();
        pair.run(choices);
        let update = new_prefix(Peer(0), "a/b");
        assert_eq!(pair.take_events(Server), [control(Peer(1), update)]);
        // Still the old one.
        pair.control(Server, Peer(0), done("b/d")).unwrap();
        pair.control(Server, Peer(1), update_ok()).unwrap();
        // `a/b/c` stays, and `a/e` can no longer be named.
        let result = pair.control(Server, Peer(0), reported("c"));
        assert!(is_api_error(&result.unwrap_err()));
        let result = pair.control(Server, Peer(0), done("e"));
        assert!(is_api_error(&result.unwrap_err()));
        pair.control(Server, Peer(0), done("c")).unwrap();
        pair.control(Server, Peer(0), reported("e")).unwrap();
        pair.run(choices);
        let expected = [
            control(Local(0), done("b/d")),
            control(Local(1), update_ok()),
            control(Local(0), done("c")),
            control(Local(0), reported("e")),
        ];
        assert_eq!(pair.take_events(Client), expected);
        // The old prefix is free, except for what the new one has.
        for (id, prefix) in [(2, "a"), (3, "a/b/c")] {
            let result = pair.control(Client, Local(id), subscribe_namespace(prefix));
            assert!(is_api_error(&result.unwrap_err()));
        }
        pair.control(Client, Local(4), subscribe_namespace("a/f"))
            .unwrap();
        for id in [0, 4] {
            pair.cancel(Client, Local(id)).unwrap();
        }
        pair.run(choices);
        pair.assert_clean();
    });
}

/// A prefix that is asked for counts, too, and so does the one from before.
#[rstest]
fn a_new_prefix_that_overlaps(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Namespaces, Tracks)] about: About,
) {
    let mut pair = accepted(version, about, "a");
    pair.control(Client, Local(1), about.request("b")).unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(1), about.ok()).unwrap();
    pair.run(&mut Choices::default());
    let result = pair.control(Client, Local(2), new_prefix(Local(0), "b/c"));
    assert!(is_api_error(&result.unwrap_err()));
    // Its own prefix does not count.
    pair.control(Client, Local(2), new_prefix(Local(0), "a/c"))
        .unwrap();
    let result = pair.control(Client, Local(3), about.request("a/d"));
    assert!(is_api_error(&result.unwrap_err()), "not before the answer");

    let mut solo = serving(version, about, "a");
    solo.bidi(StreamId::Peer(2), &about.raw(version, 2, "b"), false);
    solo.control(Peer(1), about.ok()).unwrap();
    solo.end.events.clear();
    solo.take_actions();
    let Message::RequestUpdate(update) = new_prefix(Peer(0), "b/c") else {
        unreachable!();
    };
    let frame = Frame::RequestUpdate {
        request_id: 4,
        params: update.params,
    };
    let data = answer(version, about, frame);
    solo.data(StreamId::Peer(1), &data, false);
    // An update that fails ends its request.
    let code = refused_update(&solo, about);
    assert_eq!(code, RequestErrorCode::PREFIX_OVERLAP);
    assert_eq!(solo.end.events, [cancelled(Peer(0), Some(CANCELLED))]);
    solo.assert_open();
}

/// The REQUEST_ERROR of the only update on stream 1, which ends the stream.
fn refused_update(solo: &Solo, about: About) -> RequestErrorCode {
    let context = StreamContext::Request {
        request: about.frame_type(),
        update: true,
    };
    assert!(solo.written(StreamId::Peer(1)).1, "no FIN");
    match &solo.sent_frames(StreamId::Peer(1), context)[..] {
        [Frame::RequestError(error)] => error.error_code,
        frames => panic!("{frames:?}"),
    }
}

/// 9.5.1: whoever has got the update closes the stream.
#[rstest]
fn an_update_that_fails(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
) {
    for_every_order(|choices| {
        let mut pair = accepted(version, about, "a");
        let update = |request_id| {
            let params = RequestUpdateParameters::default();
            Message::RequestUpdate(RequestUpdate::new(request_id, params))
        };
        let result = pair.control(Server, Local(1), update(Peer(0)));
        assert!(is_api_error(&result.unwrap_err()), "not the other side");
        pair.control(Client, Local(1), update(Local(0))).unwrap();
        pair.run(choices);
        assert_eq!(
            pair.take_events(Server),
            [control(Peer(1), update(Peer(0)))]
        );
        let error = refused(RequestErrorCode::EXPIRED_AUTH_TOKEN);
        pair.control(Server, Peer(1), error.clone()).unwrap();
        pair.run(choices);
        let events = pair.take_events(Server);
        assert_eq!(events, [cancelled(Peer(0), Some(CANCELLED))]);
        let events = pair.take_events(Client);
        assert_eq!(
            events,
            [control(Local(1), error), cancelled(Local(0), None)]
        );
        pair.assert_clean();
    });
}

/// Which parameters an update may have depends on its request.
#[rstest]
fn updates_that_do_not_fit(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = accepted(version, Publish, "a");
    let result = pair.control(Client, Local(1), new_prefix(Local(0), "b"));
    assert!(is_api_error(&result.unwrap_err()));
    let forward = |request_id| {
        let params = RequestUpdateParameters::default().with_forward(false);
        Message::RequestUpdate(RequestUpdate::new(request_id, params))
    };
    let result = pair.control(Client, Local(1), forward(Local(0)));
    assert!(result.is_err());
    // Only draft 22 has it for SUBSCRIBE_TRACKS.
    let mut pair = accepted(version, Tracks, "a");
    let result = pair.control(Client, Local(1), forward(Local(0)));
    assert_eq!(result.is_ok(), version == Draft22, "{result:?}");

    // Whoever serves the request cannot change it.
    let (mut solo, stream_id) = asking(version, Namespaces, "a", true);
    let frame = Frame::RequestUpdate {
        request_id: 1,
        params: RequestUpdateParameters::default(),
    };
    solo.data(stream_id, &answer(version, Namespaces, frame), false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

// ---------------------------------------------------------------------------
// What else may go wrong

/// Draft 22 contradicts itself about the parameters of SUBSCRIBE_TRACKS (3.6.2, 9.18). We accept
/// what either text allows, and send only what both allow.
#[rstest]
fn the_parameters_of_subscribe_tracks(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    let mut subscribe = SubscribeTracks::new(namespace("a"))
        .with_params(SubscribeTracksParameters::default().with_forward(false));
    let both = subscribe.clone();
    subscribe.params.priority = Some(3);
    let result = pair.control(Client, Local(0), Message::SubscribeTracks(subscribe));
    assert!(result.is_err());
    let both = Message::SubscribeTracks(both);
    pair.control(Client, Local(0), both.clone()).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server), [control(Peer(0), both)]);
}

/// 9.4.1: there is no track that such a request could be about.
#[rstest]
fn a_redirect_that_names_a_track(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
    #[values("", "track")] name: &'static str,
) {
    let mut error = RequestError::new(RequestErrorCode::REDIRECT, "");
    let full_track_name = FullTrackName::new(namespace("b"), name);
    error.redirect = Some(Box::new(Redirect::new("moqt://other/", full_track_name)));
    let mut pair = Pair::connected(version, Options::default());
    pair.control(Client, Local(0), about.request("a")).unwrap();
    pair.run(&mut Choices::default());
    let message = Message::RequestError(error.clone());
    let result = pair.control(Server, Peer(0), message.clone());
    assert_eq!(result.is_ok(), name.is_empty(), "{result:?}");

    let (mut solo, stream_id) = asking(version, about, "a", false);
    let data = answer(version, about, Frame::RequestError(error));
    solo.data(stream_id, &data, true);
    if name.is_empty() {
        assert_eq!(solo.end.events, [control(Local(0), message)]);
        solo.assert_open();
    } else {
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
    }
}

/// A client is no place to go to (9.4.1).
#[rstest]
fn a_redirect_to_another_server(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] who: Role,
    #[values("", "moqt://other/")] uri: &str,
) {
    let asks = if who == Client { Server } else { Client };
    let mut error = RequestError::new(RequestErrorCode::REDIRECT, "");
    let full_track_name = FullTrackName::new(namespace("b"), "track");
    error.redirect = Some(Box::new(Redirect::new(uri, full_track_name)));
    let subscribe = SubscribeRequest::new(FullTrackName::new(namespace("a"), "track"));
    let subscribe = Message::Subscribe(subscribe);
    let message = Message::RequestError(error.clone());
    let is_allowed = who == Server || uri.is_empty();

    let mut pair = Pair::connected(version, Options::default());
    pair.control(asks, Local(0), subscribe.clone()).unwrap();
    pair.run(&mut Choices::default());
    let result = pair.control(who, Peer(0), message.clone());
    assert_eq!(result.is_ok(), is_allowed, "{result:?}");

    // One that sends it all the same.
    let mut solo = Solo::connected(version, asks);
    solo.give_credit();
    solo.take_actions();
    solo.end.events.clear();
    solo.control(Local(0), subscribe).unwrap();
    let stream_id = created(&solo.actions);
    let error = Frame::RequestError(error);
    let error = encoded_on(version, FrameType::Subscribe, false, error);
    solo.data(stream_id, &error, true);
    if is_allowed {
        assert_eq!(solo.end.events, [control(Local(0), message)]);
        solo.assert_open();
    } else {
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
    }
}

/// 2.4.3 and 6.5: applications publish nothing there. Other names with a period are theirs.
#[rstest]
fn reserved_namespaces(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = accepted(version, Namespaces, "");
    for text in [".", "./a", ".session", ".session/a"] {
        let result = pair.control(Client, Local(1), publish_namespace(text));
        assert!(is_api_error(&result.unwrap_err()), "{text}");
        let publish = PublishRequest::new(FullTrackName::new(namespace(text), "a"));
        let result = pair.control(Client, Local(1), Message::Publish(publish));
        assert!(is_api_error(&result.unwrap_err()), "{text}");
        let result = pair.control(Server, Peer(0), reported(text));
        assert!(is_api_error(&result.unwrap_err()), "{text}");
    }
    pair.control(Client, Local(1), publish_namespace(".other"))
        .unwrap();
    pair.control(Server, Peer(0), reported("a/.session"))
        .unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server).len(), 1);

    // It is the same for every kind of request.
    let mut solo = Solo::connected(version, Server);
    let subscribe = SubscribeRequest::new(FullTrackName::new(namespace(".session"), ""));
    let frame = Frame::Subscribe {
        request_id: 0,
        subscribe,
    };
    solo.bidi(StreamId::Peer(1), &encoded(version, frame), false);
    let code = solo.refused_with(StreamId::Peer(1), FrameType::Subscribe);
    assert_eq!(code, RequestErrorCode::DOES_NOT_EXIST);
    assert_eq!(solo.end.events.len(), 1, "only the SETUP");
}

#[rstest]
fn a_request_about_namespaces_has_no_data(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Publish, Namespaces, Tracks)] about: About,
) {
    let mut pair = accepted(version, about, "a");
    for (role, request_id) in [(Client, Local(0)), (Server, Peer(0))] {
        for item in [
            begin(A, 0),
            TrackItem::BeginFetch { data_stream_id: A },
            track_ended(),
        ] {
            assert!(pair.write(role, request_id, item).is_err());
        }
        let state = FlowControlState::Blocked;
        let result = pair.command(role, Command::FlowControl { request_id, state });
        assert!(is_api_error(&result.unwrap_err()));
    }
    pair.cancel(Client, Local(0)).unwrap();
    pair.run(&mut Choices::default());
    pair.assert_clean();
}

#[rstest]
fn the_statistics(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] by_us: bool,
) {
    use MoQStatsEvent as Stats;
    let mut options = Options::default();
    options.settings.events.stats = true;
    let run = |about| {
        let mut pair = accepted_with(version, about, "a", options);
        let result = if by_us {
            pair.cancel(Client, Local(0))
        } else {
            pair.cancel(Server, Peer(0))
        };
        result.unwrap();
        pair.run(&mut Choices::default());
        [Client, Server].map(|role| std::mem::take(&mut pair.end(role).optional))
    };
    let publisher = |request_id, event| Event::PublisherStats { request_id, event };
    let subscriber = |request_id, event| Event::SubscriberStats { request_id, event };

    let [client, server] = run(Publish);
    let end = if by_us {
        Stats::PublishNamespaceDone
    } else {
        Stats::PublishNamespaceCancel
    };
    assert!(matches!(
        client[0],
        Event::PublisherStats {
            event: Stats::PublishNamespaceLatency(_),
            ..
        }
    ));
    let expected = [Stats::PublishNamespaceSuccess, end];
    let ours = expected.clone().map(|event| publisher(Local(0), event));
    assert_eq!(client[1..], ours);
    assert_eq!(server, expected.map(|event| subscriber(Peer(0), event)));

    let [client, server] = run(Namespaces);
    let mut expected = vec![Stats::SubscribeNamespaceSuccess];
    if by_us {
        expected.push(Stats::UnsubscribeNamespace);
    }
    let ours = expected.iter().cloned();
    let ours: Vec<_> = ours.map(|event| subscriber(Local(0), event)).collect();
    assert_eq!(client, ours);
    let theirs = expected.into_iter();
    let theirs: Vec<_> = theirs.map(|event| publisher(Peer(0), event)).collect();
    assert_eq!(server, theirs);

    let [client, server] = run(Tracks);
    let event = Stats::SubscribeTracksSuccess;
    assert_eq!(client, [subscriber(Local(0), event.clone())]);
    assert_eq!(server, [publisher(Peer(0), event)]);
}

#[test]
fn the_parts_of_a_namespace() {
    let full = namespace("a/b/c");
    assert!(full.starts_with(&namespace("")));
    assert!(full.starts_with(&full));
    assert!(!namespace("ab").starts_with(&namespace("a")));
    assert_eq!(full.strip_prefix(&namespace("a")), Some(namespace("b/c")));
    assert_eq!(full.strip_prefix(&full), Some(namespace("")));
    assert_eq!(full.strip_prefix(&namespace("b")), None);
    assert_eq!(namespace("a").join(&namespace("b/c")), full);
}

/// A new request may overtake the reset of the one before it. Then the peer still has the old
/// prefix, and refuses the new one.
#[rstest]
fn the_same_prefix_again(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Namespaces, Tracks)] about: About,
) {
    let mut refusals = 0;
    let mut requests = 0;
    for_every_order(|choices| {
        let mut pair = accepted(version, about, "a");
        pair.cancel(Client, Local(0)).unwrap();
        pair.control(Client, Local(1), about.request("a")).unwrap();
        pair.run(choices);
        let mut events = pair.take_events(Server);
        let cancel = cancelled(Peer(0), Some(CANCELLED));
        let index = events.iter().position(|event| *event == cancel);
        events.remove(index.unwrap());
        if events.is_empty() {
            let code = rejected_with(&pair.take_events(Client), Local(1));
            assert_eq!(code, RequestErrorCode::PREFIX_OVERLAP);
            refusals += 1;
        } else {
            assert_eq!(events, [control(Peer(1), about.request("a"))]);
            requests += 1;
            pair.cancel(Client, Local(1)).unwrap();
            pair.run(choices);
        }
        pair.assert_clean();
    });
    assert!(requests > 0);
    assert!(refusals > 0);
}
