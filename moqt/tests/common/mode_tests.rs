//! Sessions in the mode `Relay`, which have no handles. The peer is an endpoint, and cannot tell.

use std::io;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use moqt::MoQTSession;
use moqt::mode::{Endpoint, Relay};
use moqt::proto::Version::{self, Draft18, Draft22};
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode, SessionCloseErrorCode};
use moqt::proto::message::{
    ControlMessage, Goaway, PublishDone, PublishOk, PublishRequest, RequestUpdate, SubscribeOk,
    SubscribeRequest,
};
use moqt::proto::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, ReceivedItem, SubgroupIdFormat, TrackItem,
};
use moqt::proto::parameter::RequestUpdateParameters;
use moqt::proto::{Command, Error, Event, RequestId, TrackData};
use moqt::{Request, Runtime as _, SessionOutput};
use rstest::rstest;

use super::handle_tests::{begin, header, join, subscribed};
use super::live::full_track_name;
use super::runtime::timeout;
use crate::simulation::{CLIENT, Options, Reason, Simulation, address, reason};

const SECOND: Duration = Duration::from_secs(1);

fn wants(name: &'static str) -> SubscribeRequest {
    SubscribeRequest::new(full_track_name(name))
}

fn control(request_id: RequestId, message: ControlMessage) -> Command {
    Command::Control {
        request_id,
        message,
    }
}

async fn next(relay: &MoQTSession<Relay>) -> SessionOutput {
    relay.next().await.unwrap().expect("the session goes on")
}

/// The next message, whatever else comes before it.
async fn next_message(relay: &MoQTSession<Relay>) -> (RequestId, ControlMessage) {
    loop {
        if let SessionOutput::Event(Event::Control {
            request_id,
            message,
        }) = next(relay).await
        {
            return (request_id, message);
        }
    }
}

async fn next_subscribe(relay: &MoQTSession<Relay>, name: &'static str) -> RequestId {
    match next_message(relay).await {
        (request_id, ControlMessage::Subscribe(message)) => {
            assert_eq!(message.full_track_name, full_track_name(name));
            request_id
        }
        other => panic!("{other:?}"),
    }
}

fn accept(relay: &MoQTSession<Relay>, request_id: RequestId) {
    let ok = ControlMessage::SubscribeOk(SubscribeOk::default());
    relay.handle_event(control(request_id, ok)).unwrap();
}

/// A relay picks the IDs of its requests. Their answers and their data come out of the same place
/// as the requests of the peer, which may have the same numbers.
#[rstest]
fn a_request_with_an_id_of_its_own(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (relay, server) = simulation.sessions_as::<Relay, Endpoint>();
    let ours = RequestId::Local(0);
    simulation.runtime.block_on(async {
        let subscribe = ControlMessage::Subscribe(wants("ours"));
        relay.handle_event(control(ours, subscribe)).unwrap();
        let publish = async {
            let Some(Request::Subscribe(request)) = server.next_request().await.unwrap() else {
                panic!("it was sent");
            };
            let mut track = request.accept(SubscribeOk::default()).unwrap();
            let payload = Bytes::from_static(b"one");
            track
                .datagram(ObjectHeader::new(0, 0), payload, false)
                .unwrap();
            let mut stream = begin(&mut track, 1).await.unwrap();
            let payload = Bytes::from_static(b"two");
            stream.object(header(1, 0), payload).await.unwrap();
            stream.end_of_subgroup().unwrap();
            let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
            track.publish_done(done).unwrap();
        };
        let ask = server.subscribe(wants("theirs"));
        let listen = async {
            let (mut theirs, mut is_accepted, mut is_done) = (None, false, false);
            let mut payloads = Vec::new();
            while theirs.is_none() || !is_done {
                match next(&relay).await {
                    SessionOutput::Event(Event::Control {
                        request_id,
                        message: ControlMessage::Subscribe(message),
                    }) => {
                        assert_eq!(message.full_track_name, full_track_name("theirs"));
                        theirs = Some(request_id);
                        accept(&relay, request_id);
                    }
                    SessionOutput::Event(Event::Control {
                        request_id,
                        message: ControlMessage::SubscribeOk(_),
                    }) => {
                        assert_eq!(request_id, ours);
                        is_accepted = true;
                    }
                    SessionOutput::Data(data) => {
                        assert_eq!(data.request_id, ours);
                        assert!(is_accepted, "{data:?}");
                        match data.item {
                            TrackItem::Datagram { payload, .. }
                            | TrackItem::ObjectPayload { payload, .. } => payloads.push(payload),
                            TrackItem::PublishDone(_) => is_done = true,
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            payloads.sort();
            assert_eq!(payloads, ["one", "two"]);
            theirs.unwrap()
        };
        let (((), theirs), subscription) = join(join(publish, listen), ask).await;
        assert!(matches!(theirs, RequestId::Peer(_)), "{theirs:?}");

        // The answer went to the right one.
        let done = PublishDone::new(PublishDoneStatusCode::GOING_AWAY, "");
        let done = TrackData::new(theirs, TrackItem::PublishDone(done));
        relay.handle_write(done).unwrap();
        let item = subscription.unwrap().next().await.unwrap();
        let Some(TrackItem::PublishDone(done)) = item else {
            panic!("{item:?}");
        };
        assert_eq!(done.status_code, PublishDoneStatusCode::GOING_AWAY);
    });
    drop((relay, server));
    simulation.finish();
}

/// What the core refuses changes nothing: afterwards, the same things work in the right way.
#[rstest]
fn commands_that_are_wrong(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, relay) = simulation.sessions_as::<Endpoint, Relay>();
    simulation.runtime.block_on(async {
        let subscribe = |id| {
            let message = ControlMessage::Subscribe(wants("ours"));
            relay.handle_event(control(RequestId::Local(id), message))
        };
        let update = |id, existing| {
            let params = RequestUpdateParameters::default();
            let update = RequestUpdate::new(existing, params);
            let update = ControlMessage::RequestUpdate(update);
            relay.handle_event(control(RequestId::Local(id), update))
        };
        let begin = |request_id, id| {
            let item = TrackItem::BeginSubgroup {
                data_stream_id: DataStreamId::new(id),
                group: id,
                subgroup: SubgroupIdFormat::Present(0),
                priority: None,
                options: BeginSubgroupOptions::default(),
            };
            relay.handle_write(TrackData::new(request_id, item))
        };
        let (unknown, other) = (RequestId::Peer(0), RequestId::Local(5));
        let ok = || ControlMessage::SubscribeOk(SubscribeOk::default());

        // Nobody has asked for anything yet.
        assert!(relay.handle_event(control(unknown, ok())).is_err());
        assert!(begin(unknown, 0).is_err());
        assert!(update(3, other).is_err());
        let cancel = Command::Cancel {
            request_id: other,
            code: None,
        };
        assert!(relay.handle_event(cancel).is_err());

        // An ID has one request, also after an error with it.
        subscribe(0).unwrap();
        assert!(subscribe(0).is_err());
        let Some(Request::Subscribe(request)) = client.next_request().await.unwrap() else {
            panic!("it was sent");
        };
        let track = request.accept(SubscribeOk::default()).unwrap();
        assert!(matches!(
            next_message(&relay).await,
            (RequestId::Local(0), ControlMessage::SubscribeOk(_))
        ));
        assert!(update(0, RequestId::Local(0)).is_err());
        update(3, RequestId::Local(0)).unwrap();

        // The client asks as well. Its request cannot be answered twice.
        let ask = client.subscribe(wants("theirs"));
        let answer = async {
            let request_id = next_subscribe(&relay, "theirs").await;
            assert!(begin(RequestId::Local(5), 0).is_err());
            accept(&relay, request_id);
            assert!(relay.handle_event(control(request_id, ok())).is_err());
            begin(request_id, 0).unwrap();
            assert!(begin(request_id, 0).is_err());
            begin(request_id, 1).unwrap();
        };
        let (subscription, ()) = join(ask, answer).await;
        let mut subscription = subscription.unwrap();
        let mut groups = Vec::new();
        while groups.len() < 2 {
            if let Some(TrackItem::BeginSubgroup { group, .. }) = subscription.next().await.unwrap()
            {
                groups.push(group);
            }
        }
        groups.sort_unstable();
        assert_eq!(groups, [0, 1]);
        assert!(!relay.is_closed() && !client.is_closed());
        drop((track, subscription));
    });
    drop((client, relay));
    simulation.finish();
}

/// The task of a relay can wait for other things, too. What comes meanwhile stays, and comes once
/// and in order.
#[rstest]
fn a_relay_that_stops_waiting(#[values(Draft18, Draft22)] version: Version) {
    const COUNT: u64 = 500;
    let mut options = Options::new(version);
    // Far less than what comes.
    options
        .server
        .settings
        .buffering_thresholds
        .per_session_receive = 50_000;
    let simulation = Simulation::new(&options);
    let (client, relay) = simulation.sessions_as::<Endpoint, Relay>();
    let runtime = simulation.runtime.clone();
    let track = runtime.block_on(async {
        let publish = async {
            let request = PublishRequest::new(full_track_name("a"));
            let mut track = client.publish(request).await.unwrap();
            let mut stream = begin(&mut track, 0).await.unwrap();
            for id in 0..COUNT {
                let payload = Bytes::from(vec![id as u8; 1000]);
                stream.object(header(0, id), payload).await.unwrap();
            }
            stream.end_of_subgroup().unwrap();
            track
        };
        let listen = async {
            let (request_id, _) = next_message(&relay).await;
            let ok = ControlMessage::PublishOk(PublishOk::default());
            relay.handle_event(control(request_id, ok)).unwrap();
            let (mut objects, mut size) = (Vec::new(), 0);
            let mut given_up = 0;
            loop {
                // It is asked once, and then forgotten.
                let output = {
                    let mut next = pin!(relay.next());
                    next.as_mut().poll(&mut Context::from_waker(Waker::noop()))
                };
                let output = match output {
                    Poll::Ready(output) => output.unwrap().unwrap(),
                    Poll::Pending => {
                        given_up += 1;
                        runtime.sleep(Duration::from_millis(5)).await;
                        continue;
                    }
                };
                match output {
                    SessionOutput::Data(TrackData {
                        item: TrackItem::BeginObject { header, .. },
                        ..
                    }) => {
                        assert_eq!(size % 1000, 0);
                        objects.push(header.id);
                    }
                    SessionOutput::Data(TrackData {
                        item: TrackItem::ObjectPayload { payload, .. },
                        ..
                    }) => {
                        let id = *objects.last().unwrap() as u8;
                        assert!(payload.iter().all(|byte| *byte == id));
                        size += payload.len();
                    }
                    SessionOutput::Data(TrackData {
                        item: TrackItem::EndOfSubgroup { .. },
                        ..
                    }) => break,
                    _ => {}
                }
            }
            assert!(given_up > 10, "{given_up}");
            assert_eq!(size, COUNT as usize * 1000);
            assert!(objects.into_iter().eq(0..COUNT));
        };
        join(publish, listen).await.0
    });
    drop((client, track, relay));
    simulation.finish();
}

#[derive(Debug, Clone, Copy)]
enum End {
    Goaway,
    Drain,
    Close,
}

/// A relay can end its session with a command, or with the method that every session has.
#[rstest]
fn the_end_of_a_relay_session(
    #[values(Draft18, Draft22)] version: Version,
    #[values(End::Goaway, End::Drain, End::Close)] end: End,
    #[values(false, true)] by_command: bool,
) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, relay) = simulation.sessions_as::<Endpoint, Relay>();
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let ask = client.subscribe(wants("a"));
        let answer = async {
            let request_id = next_subscribe(&relay, "a").await;
            accept(&relay, request_id);
        };
        let subscription = join(ask, answer).await.0.unwrap();

        let over = async {
            let code = SessionCloseErrorCode::NO_ERROR;
            if by_command {
                let command = match end {
                    End::Goaway => Command::Goaway(Goaway::default()),
                    End::Drain => Command::Drain,
                    End::Close => Command::Close {
                        code,
                        reason: String::new(),
                    },
                };
                relay.handle_event(command).unwrap();
            } else {
                match end {
                    End::Goaway => relay.goaway(Goaway::default()).await.unwrap(),
                    End::Drain => relay.drain().await.unwrap(),
                    End::Close => relay.close().await,
                }
            }
            while relay.next().await.unwrap().is_some() {}
            assert!(relay.is_closed());
            // It stays that way, and nothing goes in any more.
            assert_eq!(relay.handle_event(Command::Drain), Err(Error::Closed));
            relay.close().await;
        };
        let leave = async {
            if matches!(end, End::Goaway) {
                let event = client.next_event().await.unwrap();
                assert!(matches!(event, Some(Event::Goaway(_))), "{event:?}");
            }
            if matches!(end, End::Goaway | End::Drain) {
                runtime.sleep(SECOND).await;
                assert!(!relay.is_closed(), "the subscription is still open");
                let refused = client.subscribe(wants("b")).await;
                assert!(refused.is_err());
            }
            drop(subscription);
            assert!(client.next_request().await.unwrap().is_none());
        };
        let both = join(over, leave);
        timeout(&runtime, 5 * SECOND, both).await.expect("too slow");
    });
    drop((client, relay));
    simulation.finish();
}

/// Requests that wait are refused at once. But a subscriber that does not read keeps its
/// subscription open, and the relay cannot tell it that this has ended. So that takes as long as
/// the application of any session gets.
#[rstest]
fn a_relay_session_that_is_dropped_while_it_writes(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_read: bool,
) {
    let mut options = Options::new(version);
    let thresholds = &mut options.client.settings.buffering_thresholds;
    thresholds.per_request_receive = 10_000;
    thresholds.per_session_receive = 50_000;
    let simulation = Simulation::new(&options);
    let (client, relay) = simulation.sessions_as::<Endpoint, Relay>();
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let ask = client.subscribe(wants("a"));
        let answer = async {
            let request_id = next_subscribe(&relay, "a").await;
            accept(&relay, request_id);
            request_id
        };
        let (subscription, request_id) = join(ask, answer).await;
        let mut subscription = subscription.unwrap();

        // Until there is no room any more.
        let write = |item| relay.handle_write(TrackData::new(request_id, item));
        let (data_stream_id, mut written) = (DataStreamId::new(0), 0);
        write(TrackItem::BeginSubgroup {
            data_stream_id,
            group: 0,
            subgroup: SubgroupIdFormat::Present(0),
            priority: None,
            options: BeginSubgroupOptions::default(),
        })
        .unwrap();
        // It has to come again if it is refused. Returns `false` if that does not help.
        let write_again = async |item: TrackItem| {
            for _ in 0..100 {
                if write(item.clone()).is_ok() {
                    return true;
                }
                runtime.sleep(Duration::from_millis(10)).await;
            }
            false
        };
        loop {
            let begin = TrackItem::BeginObject {
                data_stream_id,
                header: header(0, written),
                length: 1000,
                at: runtime.now(),
            };
            let payload = Bytes::from(vec![7; 1000]);
            let payload = TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            };
            if !write_again(begin).await || !write_again(payload).await {
                break;
            }
            written += 1;
        }
        assert!((100..2000).contains(&written), "{written}");

        // One is read, but has no answer. The other one is not read.
        let mut waiting = pin!(join(
            client.subscribe(wants("b")),
            client.subscribe(wants("c"))
        ));
        let none = timeout(&runtime, SECOND, waiting.as_mut()).await;
        assert!(none.is_none());
        next_subscribe(&relay, "b").await;
        let start = runtime.now();
        drop(relay);

        let refused = client.subscribe(wants("d")).await.unwrap_err();
        let moqt::Error::Request(error) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(error.error_code, RequestErrorCode::GOING_AWAY);
        assert!(runtime.now() - start < SECOND);
        if is_read {
            // What was written still arrives.
            let mut objects = 0;
            while objects < written {
                if let Some(ReceivedItem::Object(_)) = subscription.next_object().await.unwrap() {
                    objects += 1;
                }
            }
            assert!(runtime.now() - start < 5 * SECOND);
        }
        let (b, c) = waiting.await;
        assert!(matches!(b, Err(moqt::Error::Closed { .. })), "{b:?}");
        let Err(moqt::Error::Request(error)) = c else {
            panic!("{c:?}");
        };
        assert_eq!(error.error_code, RequestErrorCode::GOING_AWAY);
        let took = runtime.now() - start;
        assert!((10 * SECOND..12 * SECOND).contains(&took), "{took:?}");
        assert!(client.is_closed());
        drop(subscription);
    });
    drop(client);
    simulation.finish();
}

/// The connection of the relay is lost while a subscription is open and a request is not read yet.
/// The request can still be read, then comes the end of its own request, and then the reason.
#[rstest]
fn a_relay_that_loses_its_connection(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (relay, server) = simulation.sessions_as::<Relay, Endpoint>();
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let ask = server.subscribe(wants("a"));
        let answer = async { accept(&relay, next_subscribe(&relay, "a").await) };
        let mut subscription = join(ask, answer).await.0.unwrap();
        let mut waiting = pin!(server.subscribe(wants("b")));
        let none = timeout(&runtime, SECOND, waiting.as_mut()).await;
        assert!(none.is_none());

        runtime.world().error = Some((address(CLIENT), io::ErrorKind::PermissionDenied));
        // Something to send, so that the task looks at its socket.
        let subscribe = ControlMessage::Subscribe(wants("c"));
        let command = control(RequestId::Local(0), subscribe);
        relay.handle_event(command).unwrap();
        runtime.sleep(SECOND).await;
        assert!(relay.is_closed());
        next_subscribe(&relay, "b").await;
        // Its own request has no answer, and never will.
        let (request_id, message) = next_message(&relay).await;
        assert_eq!(request_id, RequestId::Local(0));
        assert!(
            matches!(message, ControlMessage::RequestError(_)),
            "{message:?}"
        );
        let error = loop {
            match relay.next().await {
                Ok(output) => assert!(output.is_some(), "this is no clean end"),
                Err(error) => break error,
            }
        };
        assert_eq!(reason(&error), Reason::SocketFailed);
        assert!(relay.next().await.is_err());
        relay.close().await; // Nobody can be told.

        // The peer finds out later, in all of its handles.
        assert!(matches!(waiting.await, Err(moqt::Error::Transport(_))));
        let item = subscription.next().await.unwrap();
        let Some(TrackItem::PublishDone(done)) = item else {
            panic!("{item:?}");
        };
        assert_eq!(done.status_code, PublishDoneStatusCode::INTERNAL_ERROR);
        assert!(server.next_event().await.is_err());
    });
    drop((relay, server));
    simulation.finish();
}

/// A session of an endpoint can have the same peer at the same time.
#[test]
fn two_modes_side_by_side() {
    let simulation = Simulation::new(&Options::new(Draft22));
    let (a, relay) = simulation.sessions_as::<Endpoint, Relay>();
    let (b, server) = simulation.sessions();
    simulation.runtime.block_on(async {
        let (subscription, track) = subscribed(&b, &server, "a").await;
        let ask = a.subscribe(wants("a"));
        let answer = async { accept(&relay, next_subscribe(&relay, "a").await) };
        let other = join(ask, answer).await.0.unwrap();
        drop((subscription, track, other));
    });
    drop((a, relay, b, server));
    simulation.finish();
}
