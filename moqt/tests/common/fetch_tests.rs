//! FETCH, fills, TRACK_STATUS, and what else can be said about one request.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::Version;
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use moqt::proto::filter::LocationFilter;
use moqt::proto::message::{
    Fetch, FetchOk, Goaway, PublishDone, PublishStateNotify, RequestError, RequestUpdateOk,
    SubscribeOk, SubscribeRequest, TrackStatus, TrackStatusOk,
};
use moqt::proto::object::{ObjectHeader, ObjectOrigin, ReceivedItem, TrackItem};
use moqt::proto::parameter::{
    FetchParameters, FillParameters, GroupOrder, RequestUpdateParameters, SubscribeParameters,
};
use moqt::proto::track::AbsoluteLocation;
use moqt::{
    Error, FetchHandle, FetchPublisher, FetchStreamPublisher, IncomingRequest, MoQTSession,
    PayloadPermit, Request, RequestNotice, Runtime, StreamPublisher, SubscriptionHandle,
    TrackPublisher,
};
use rstest::rstest;

use Version::{Draft18, Draft22};

use super::handle_tests::{begin, code, give_up_after, join};
use super::live::full_track_name;
use super::network::Link;
use super::runtime::timeout;
use super::stock::{Collector, Stock, collect, from_the_past};
use crate::simulation::{Options, STRIDE, Simulation};

const SECOND: Duration = Duration::from_secs(1);
const CANCELLED: ResetStreamErrorCode = ResetStreamErrorCode::CANCELLED;

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

const fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

fn header(group: u64, object: u64) -> ObjectHeader {
    ObjectHeader::new(group, object)
        .with_subgroup(0)
        // It has to be there before the answer.
        .with_priority(100)
}

/// All of these groups.
fn groups(first: u64, last: u64) -> Fetch {
    Fetch::new(full_track_name("a")).with_params(FetchParameters::default().with_filter(
        LocationFilter::AbsoluteStartGroupEnd {
            start: at(first, 0),
            end_group: last,
        },
    ))
}

async fn next_fetch(session: &MoQTSession) -> IncomingRequest<Fetch> {
    match session.next_request().await.unwrap() {
        Some(Request::Fetch(request)) => request,
        other => panic!("{other:?}"),
    }
}

async fn next_subscribe(session: &MoQTSession) -> IncomingRequest<SubscribeRequest> {
    match session.next_request().await.unwrap() {
        Some(Request::Subscribe(request)) => request,
        other => panic!("{other:?}"),
    }
}

/// Both sides of a FETCH that was accepted.
async fn fetched(client: &MoQTSession, server: &MoQTSession) -> (FetchHandle, FetchPublisher) {
    let handle = client.fetch(groups(0, 9)).unwrap();
    let request = next_fetch(server).await;
    let publisher = request.accept(FetchOk::new(at(9, 9), false)).unwrap();
    (handle, publisher)
}

async fn subscribed(
    client: &MoQTSession,
    server: &MoQTSession,
    request: SubscribeRequest,
    ok: SubscribeOk,
) -> (SubscriptionHandle, TrackPublisher) {
    let accept = async { next_subscribe(server).await.accept(ok).unwrap() };
    let (subscription, track) = join(client.subscribe(request), accept).await;
    (subscription.unwrap(), track)
}

async fn all(fetch: &mut FetchHandle) -> Result<Collector, Error> {
    let mut collector = Collector::default();
    while let Some(item) = fetch.next().await? {
        collector.take(item);
    }
    Ok(collector)
}

/// Runs `test` with both ends, and then nothing is left.
pub fn with_sessions(
    options: &Options,
    test: impl AsyncFnOnce(&Simulation, &MoQTSession, &MoQTSession),
) {
    let simulation = Simulation::new(options);
    let (client, server) = simulation.sessions();
    simulation
        .runtime
        .block_on(test(&simulation, &client, &server));
    drop((client, server));
    simulation.finish();
}

// ---------------------------------------------------------------------------
// Objects in pieces

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Live,
    /// Only draft 22 has it.
    Fill,
    Fetch,
}

/// The two types have the same methods for this.
enum Stream {
    Live(StreamPublisher),
    Past(FetchStreamPublisher),
}

impl Stream {
    async fn begin_object(&mut self, header: ObjectHeader, length: u64, at: std::time::Instant) {
        let result = match self {
            Self::Live(stream) => stream.begin_object(header, length, at).await,
            Self::Past(stream) => stream.begin_object(header, length, at).await,
        };
        result.unwrap();
    }

    async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        match self {
            Self::Live(stream) => stream.object_payload(payload).await,
            Self::Past(stream) => stream.object_payload(payload).await,
        }
    }

    async fn await_ready_to_consume(&mut self) -> Result<PayloadPermit<'_>, Error> {
        match self {
            Self::Live(stream) => stream.await_ready_to_consume().await,
            Self::Past(stream) => stream.await_ready_to_consume().await,
        }
    }

    fn end(self) {
        let result = match self {
            Self::Live(stream) => stream.end_of_subgroup(),
            Self::Past(stream) => stream.end_of_fetch(),
        };
        result.unwrap();
    }
}

/// Each piece is given up twice after so many polls, and then made again. Those that were accepted
/// are not. So the object arrives with each byte once, and in its place. With a permit, only the
/// wait for it is given up, and permits that come anyway are not used.
#[rstest]
fn pieces_that_are_given_up(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Kind::Live, Kind::Fill, Kind::Fetch)] kind: Kind,
    #[values(0, 1, 2, 3)] polls: usize,
    #[values(false, true)] by_permit: bool,
) {
    if (version, kind) == (Draft18, Kind::Fill) {
        return;
    }
    let pieces = (0..12_usize).map(|piece| {
        let size = 20_000 + piece % 3 * 40_000;
        let bytes = (0..size).map(|at| (piece * 20 + at % 19) as u8);
        bytes.collect::<Bytes>()
    });
    let pieces: Vec<Bytes> = pieces.collect();
    let whole = pieces.concat();
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            let write = async |mut stream: Stream| {
                let (length, now) = (whole.len() as u64, simulation.runtime.now());
                let mut header = header(0, 0);
                if kind == Kind::Live {
                    header.priority = None; // That of the subgroup.
                }
                stream.begin_object(header, length, now).await;
                let mut given_up = 0;
                for piece in &pieces {
                    if by_permit {
                        for _ in 0..2 {
                            let wait = stream.await_ready_to_consume();
                            match give_up_after(polls, wait).await {
                                Some(permit) => drop(permit.unwrap()),
                                None => given_up += 1,
                            }
                        }
                        let permit = stream.await_ready_to_consume().await.unwrap();
                        permit.object_payload(piece.clone()).unwrap();
                        continue;
                    }
                    let mut is_accepted = false;
                    for _ in 0..2 {
                        let write = stream.object_payload(piece.clone());
                        match give_up_after(polls, write).await {
                            Some(result) => {
                                result.unwrap();
                                is_accepted = true;
                                break;
                            }
                            None => given_up += 1,
                        }
                    }
                    if !is_accepted {
                        stream.object_payload(piece.clone()).await.unwrap();
                    }
                }
                // The last one may still wait.
                stream.end();
                assert!(given_up > 0 || polls > 1, "there was always room");
            };
            let (mut payload, mut others) = (Vec::new(), Vec::new());
            let mut take = |item| match item {
                TrackItem::ObjectPayload { payload: piece, .. } => payload.extend(piece),
                TrackItem::BeginObject { length, .. } => assert_eq!(length, whole.len() as u64),
                item => others.push(item),
            };
            if kind == Kind::Fetch {
                let (mut fetch, mut publisher) = fetched(client, server).await;
                let publish = async {
                    let stream = publisher.begin_fetch().await.unwrap();
                    write(Stream::Past(stream)).await;
                };
                let receive = async {
                    while let Some(item) = fetch.next().await.unwrap() {
                        take(item);
                    }
                };
                join(publish, receive).await;
            } else {
                let mut request = SubscribeRequest::new(full_track_name("a"));
                let mut ok = SubscribeOk::default();
                if kind == Kind::Fill {
                    request = from_the_past(full_track_name("a"), LocationFilter::None);
                    ok.largest = Some(at(0, 0));
                }
                let (mut subscription, mut track) = subscribed(client, server, request, ok).await;
                let publish = async {
                    let stream = if kind == Kind::Fill {
                        Stream::Past(track.begin_fill(None).await.unwrap())
                    } else {
                        Stream::Live(begin(&mut track, 0).await.unwrap())
                    };
                    write(stream).await;
                    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
                    track.publish_done(done).unwrap();
                };
                let receive = async {
                    while let Some(item) = subscription.next().await.unwrap() {
                        take(item);
                    }
                };
                join(publish, receive).await;
            }
            assert!(payload == whole, "{} of {}", payload.len(), whole.len());
            let is_cut = |item: &TrackItem| matches!(item, TrackItem::Reset { .. });
            assert!(!others.iter().any(is_cut), "{others:?}");
        },
    );
}

// ---------------------------------------------------------------------------
// FETCH

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    First,
    Between,
    Last,
}

/// The answer and the data are on two streams, and nobody has to send one of them first.
#[rstest]
fn a_fetch_and_its_answer_in_every_order(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Answer::First, Answer::Between, Answer::Last)] answer: Answer,
    #[values(false, true)] waits_for_answer: bool,
) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let mut fetch = client.fetch(groups(1, 4)).unwrap();
        let ok = || FetchOk::new(at(4, 7), true);
        let publish = async {
            let request = next_fetch(server).await;
            assert_eq!(request.params.filter, groups(1, 4).params.filter);
            let mut publisher = if answer == Answer::First {
                request.accept(ok()).unwrap()
            } else {
                request.accept_later()
            };
            let mut stream = publisher.begin_fetch().await.unwrap();
            assert!(publisher.begin_fetch().await.is_err(), "it has only one");
            for id in 0..3 {
                let payload = Bytes::from(vec![id as u8; 5000]);
                stream.object(header(1, id), payload).await.unwrap();
            }
            stream.end_of_non_existent_range(at(1, 9)).await.unwrap();
            if answer == Answer::Between {
                publisher.fetch_ok(ok()).unwrap();
            }
            stream.end_of_unknown_range(at(2, 4)).await.unwrap();
            let mut timed_out = stream.end_of_timed_out_range(at(3, 4)).await;
            if version == Draft18 {
                assert!(timed_out.is_err());
                timed_out = stream.end_of_unknown_range(at(3, 4)).await;
            }
            timed_out.unwrap();
            // An object of an unknown size, in pieces.
            let now = std::time::Instant::now();
            stream.begin_object(header(4, 7), 4, now).await.unwrap();
            for piece in [&b"ab"[..], b"cd"] {
                stream.object_payload(Bytes::from(piece)).await.unwrap();
            }
            stream.end_of_fetch().unwrap();
            if answer == Answer::Last {
                publisher.fetch_ok(ok()).unwrap();
            }
            assert!(publisher.fetch_ok(ok()).is_err(), "it has one answer");
            assert!(
                publisher
                    .take_updates()
                    .unwrap()
                    .next()
                    .await
                    .unwrap()
                    .is_none()
            );
        };
        let receive = async {
            if waits_for_answer {
                assert_eq!(fetch.fetch_ok().await.unwrap(), ok());
            }
            let all = all(&mut fetch).await.unwrap();
            assert_eq!(fetch.next().await.unwrap(), None);
            assert_eq!(fetch.fetch_ok().await.unwrap(), ok());
            all
        };
        let ((), received) = join(publish, receive).await;
        assert_eq!(received.order, [at(1, 0), at(1, 1), at(1, 2), at(4, 7)]);
        assert_eq!(received.objects[&at(1, 2)], vec![2; 5000]);
        assert_eq!(received.objects[&at(4, 7)], &b"abcd"[..]);
        let [
            TrackItem::BeginFetch { .. },
            TrackItem::EndOfNonExistentRange { end: first, .. },
            TrackItem::EndOfUnknownRange { end: second, .. },
            timed_out,
            TrackItem::EndOfFetch { .. },
        ] = &received.others[..]
        else {
            panic!("{:?}", received.others);
        };
        assert_eq!((*first, *second), (at(1, 9), at(2, 4)));
        match timed_out {
            TrackItem::EndOfTimedOutRange { end, .. } if version == Draft22 => {
                assert_eq!(*end, at(3, 4));
            }
            TrackItem::EndOfUnknownRange { end, .. } if version == Draft18 => {
                assert_eq!(*end, at(3, 4));
            }
            other => panic!("{other:?}"),
        }
        assert!(client.fetch(groups(0, 0)).is_ok(), "the session goes on");
    });
}

/// Whoever reads gets the refusal, and gets it again.
#[rstest]
fn a_fetch_that_is_refused(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        for rejects in [true, false] {
            let mut fetch = client.fetch(groups(0, 1)).unwrap();
            let request = next_fetch(server).await;
            let expected = if rejects {
                let code = RequestErrorCode::DOES_NOT_EXIST;
                let request = Request::Fetch(request);
                request.reject(RequestError::new(code, "")).unwrap();
                code
            } else {
                drop(request);
                RequestErrorCode::NOT_SUPPORTED
            };
            assert_eq!(code(&fetch.next().await.unwrap_err()), expected);
            assert_eq!(code(&fetch.fetch_ok().await.unwrap_err()), expected);
            assert_eq!(code(&fetch.next().await.unwrap_err()), expected);
        }
        // Nothing can be in it.
        let nothing = Fetch::new(full_track_name("a"))
            .with_params(FetchParameters::default().with_filter(LocationFilter::NextObject));
        assert!(matches!(client.fetch(nothing), Err(Error::Api(_))));
    });
}

/// The publisher stops at each point where it can.
#[rstest]
fn a_publisher_of_a_fetch_that_stops(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            let internal_error = ResetStreamErrorCode::INTERNAL_ERROR;
            // Without an answer, also if the stream has begun.
            for begins in [false, true] {
                let mut fetch = client.fetch(groups(0, 9)).unwrap();
                let mut publisher = next_fetch(server).await.accept_later();
                let stream = if begins {
                    let mut stream = publisher.begin_fetch().await.unwrap();
                    let payload = Bytes::from_static(b"x");
                    stream.object(header(0, 0), payload).await.unwrap();
                    Some(stream)
                } else {
                    None
                };
                drop(publisher);
                let error = all(&mut fetch).await.unwrap_err();
                assert_eq!(code(&error), RequestErrorCode::INTERNAL_ERROR);
                if let Some(mut stream) = stream {
                    let error = stream.object(header(0, 1), Bytes::new()).await;
                    assert!(matches!(error, Err(Error::DeliveryCancelled(_))));
                }
            }
            // While the stream waits for the subscriber, who does not read.
            let fetch = client.fetch(groups(0, 9)).unwrap();
            let mut publisher = next_fetch(server).await.accept_later();
            let mut stream = publisher.begin_fetch().await.unwrap();
            let publish = async {
                for id in 0.. {
                    let payload = Bytes::from(vec![0; 100_000]);
                    if let Err(error) = stream.object(header(0, id), payload).await {
                        return error;
                    }
                }
                unreachable!()
            };
            let stop = async {
                simulation.runtime.sleep(5 * SECOND).await;
                drop(publisher);
            };
            let (error, ()) = join(publish, stop).await;
            assert!(matches!(error, Error::DeliveryCancelled(_)), "{error:?}");
            drop(fetch);
            // Without the stream. The subscriber gets one that ends at once.
            let (mut fetch, publisher) = fetched(client, server).await;
            fetch.fetch_ok().await.unwrap(); // Otherwise the end would overtake it.
            drop(publisher);
            let received = all(&mut fetch).await.unwrap();
            assert!(matches!(
                received.others[..],
                [TrackItem::BeginFetch { .. }, TrackItem::Reset { code, .. }] if code == internal_error
            ));
            // In the middle of the stream, with a code and without.
            for code in [Some(ResetStreamErrorCode::MALFORMED_TRACK), None] {
                let (mut fetch, mut publisher) = fetched(client, server).await;
                let mut stream = publisher.begin_fetch().await.unwrap();
                drop(publisher); // It is not needed any more.
                let payload = Bytes::from_static(b"x");
                stream.object(header(0, 0), payload).await.unwrap();
                loop {
                    let item = fetch.next().await.unwrap().unwrap();
                    if matches!(item, TrackItem::ObjectPayload { .. }) {
                        break;
                    }
                }
                match code {
                    Some(code) => stream.reset(code).unwrap(),
                    None => drop(stream),
                }
                let expected = code.unwrap_or(CANCELLED);
                let item = fetch.next().await.unwrap();
                assert!(
                    matches!(item, Some(TrackItem::Reset { code, .. }) if code == expected),
                    "{item:?}"
                );
                assert_eq!(fetch.next().await.unwrap(), None);
            }
        },
    );
}

#[rstest]
fn a_subscriber_that_gives_up_a_fetch(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            // Before anybody has seen it.
            drop(client.fetch(groups(0, 0)).unwrap());
            simulation.runtime.sleep(ms(200)).await;
            // While the publisher thinks about it.
            let fetch = client.fetch(groups(0, 9)).unwrap();
            let request = next_fetch(server).await;
            fetch.fetch_cancel(CANCELLED);
            simulation.runtime.sleep(ms(200)).await;
            let mut publisher = request.accept(FetchOk::new(at(0, 0), false)).unwrap();
            let error = publisher.begin_fetch().await.unwrap_err();
            assert!(matches!(error, Error::DeliveryCancelled(_)), "{error:?}");
            assert!(
                publisher
                    .take_updates()
                    .unwrap()
                    .next()
                    .await
                    .unwrap()
                    .is_none()
            );
            // While it sends.
            let (mut fetch, mut publisher) = fetched(client, server).await;
            let mut stream = publisher.begin_fetch().await.unwrap();
            let receive = async {
                for _ in 0..10 {
                    fetch.next().await.unwrap().unwrap();
                }
                drop(fetch);
            };
            let publish = async {
                for id in 0.. {
                    let payload = Bytes::from(vec![0; 20_000]);
                    if let Err(error) = stream.object(header(0, id), payload).await {
                        return error;
                    }
                }
                unreachable!()
            };
            let ((), error) = join(receive, publish).await;
            assert!(matches!(error, Error::DeliveryCancelled(_)), "{error:?}");
            assert!(
                publisher
                    .take_updates()
                    .unwrap()
                    .next()
                    .await
                    .unwrap()
                    .is_none()
            );
        },
    );
}

/// Who does not read stops the publisher, and nobody else.
#[rstest]
fn a_large_fetch_waits_for_its_reader(#[values(Draft18, Draft22)] version: Version) {
    const COUNT: u64 = 100;
    const SIZE: usize = 50_000;
    let mut options = Options::new(version);
    options.down.bits_per_second = 100_000_000;
    with_sessions(&options, async |simulation, client, server| {
        let (mut fetch, mut publisher) = fetched(client, server).await;
        let sent = std::cell::Cell::new(0);
        let publish = async {
            let mut stream = publisher.begin_fetch().await.unwrap();
            for id in 0..COUNT {
                let payload = Bytes::from(vec![id as u8; SIZE]);
                stream.object(header(0, id), payload).await.unwrap();
                sent.set(id);
            }
            stream.end_of_fetch().unwrap();
        };
        let receive = async {
            simulation.runtime.sleep(2 * SECOND).await;
            assert!(sent.get() < COUNT * 3 / 4, "{}", sent.get());
            // Meanwhile, there is room for others.
            let ok = SubscribeOk::default();
            let request = SubscribeRequest::new(full_track_name("b"));
            drop(subscribed(client, server, request, ok).await);
            all(&mut fetch).await.unwrap()
        };
        let ((), received) = join(publish, receive).await;
        assert_eq!(received.objects.len() as u64, COUNT);
        for (location, payload) in &received.objects {
            assert_eq!(payload.len(), SIZE);
            assert!(payload.iter().all(|byte| *byte == location.object as u8));
        }
    });
}

#[rstest]
fn a_fetch_that_changes_its_priority(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let (mut fetch, mut publisher) = fetched(client, server).await;
        fetch.fetch_ok().await.unwrap();
        let mut stream = publisher.begin_fetch().await.unwrap();
        let params = RequestUpdateParameters::default().with_priority(7);
        let mut updates = publisher.take_updates().unwrap();
        let accept = async {
            let update = updates.next().await.unwrap().unwrap();
            assert_eq!(update.params.priority, Some(7));
            update.accept(RequestUpdateOk::default()).unwrap();
        };
        let (ok, ()) = join(fetch.request_update(params), accept).await;
        ok.unwrap();
        // The task for updates ends with the stream.
        let end = async {
            let payload = Bytes::from_static(b"x");
            stream.object(header(0, 0), payload).await.unwrap();
            stream.end_of_fetch().unwrap();
        };
        let (update, ()) = join(updates.next(), end).await;
        assert!(update.unwrap().is_none());
        assert_eq!(all(&mut fetch).await.unwrap().order, [at(0, 0)]);
    });
}

/// The order of the groups, and what a FETCH says about the end of the track.
#[rstest]
fn a_fetch_from_the_newest_group(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            let stock = Arc::new(Stock::default());
            for (group, object) in [(0, 0), (0, 1), (1, 0), (2, 0), (2, 1), (3, 0)] {
                stock.push(group, object, vec![1; 100]);
            }
            stock.finish();
            let runtime = simulation.dyn_runtime();
            let serve = stock.clone().serve(runtime.clone(), server.clone());
            runtime.spawn(Box::pin(async {
                serve.await.unwrap();
            }));
            let mut request = groups(0, 2);
            request.params.group_order = Some(GroupOrder::NewestFirst);
            let mut fetch = client.fetch(request).unwrap();
            let received = all(&mut fetch).await.unwrap();
            let expected = [at(2, 0), at(2, 1), at(1, 0), at(0, 0), at(0, 1)];
            assert_eq!(received.order, expected);
            assert!(!fetch.fetch_ok().await.unwrap().end_of_track);
            let mut fetch = client.fetch(groups(3, 100)).unwrap();
            let ok = fetch.fetch_ok().await.unwrap();
            assert_eq!((ok.end_location, ok.end_of_track), (at(3, 0), true));
            let error = client
                .fetch(groups(4, 5))
                .unwrap()
                .next()
                .await
                .unwrap_err();
            assert_eq!(code(&error), RequestErrorCode::INVALID_RANGE);
            client.close().await;
        },
    );
}

/// A FETCH is given up after each poll, on both sides, and the session is as good as before.
#[rstest]
fn a_fetch_that_is_dropped_at_every_await(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            // In real time, only some of them.
            for polls in (0..).step_by(STRIDE) {
                let whole = async {
                    let (mut fetch, mut publisher) = fetched(client, server).await;
                    let publish = async {
                        let mut stream = publisher.begin_fetch().await.unwrap();
                        for id in 0..3 {
                            let payload = Bytes::from(vec![1; 40_000]);
                            stream.object(header(0, id), payload).await.unwrap();
                        }
                        stream.end_of_fetch().unwrap();
                    };
                    let ((), received) = join(publish, all(&mut fetch)).await;
                    assert_eq!(received.unwrap().order.len(), 3);
                };
                if give_up_after(polls, whole).await.is_some() {
                    assert!(polls > 5);
                    break;
                }
                // What was cancelled may still be on its way.
                simulation.runtime.sleep(ms(200)).await;
                while let Some(request) =
                    timeout(&simulation.runtime, Duration::ZERO, server.next_request()).await
                {
                    drop(request);
                }
            }
        },
    );
}

/// Those who wait learn that the session has ended, and why.
#[rstest]
fn a_session_that_ends_during_a_fetch(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let mut unanswered = client.fetch(groups(0, 1)).unwrap();
        let request = next_fetch(server).await;
        let (mut fetch, mut publisher) = fetched(client, server).await;
        let mut stream = publisher.begin_fetch().await.unwrap();
        while !matches!(fetch.next().await, Ok(Some(TrackItem::BeginFetch { .. }))) {}
        server.close().await;
        let error = unanswered.next().await.unwrap_err();
        assert!(
            matches!(error, Error::Closed { by_peer: true, .. }),
            "{error:?}"
        );
        let error = unanswered.fetch_ok().await.unwrap_err();
        assert!(
            matches!(error, Error::Closed { by_peer: true, .. }),
            "{error:?}"
        );
        let item = fetch.next().await.unwrap();
        assert!(matches!(item, Some(TrackItem::Reset { .. })), "{item:?}");
        assert_eq!(fetch.next().await.unwrap(), None);
        assert!(stream.object(header(0, 0), Bytes::new()).await.is_err());
        assert!(client.fetch(groups(0, 1)).is_err());
        drop(request);
    });
}

// ---------------------------------------------------------------------------
// Fills

/// The exit criterion of phase 7: a late subscriber gets what is live and what was before, with
/// no gap and nothing twice, and does the same at both versions.
#[rstest]
#[case(LocationFilter::None, Some(at(0, 0)))]
#[case(LocationFilter::RelativeStart(2), None)]
#[case(LocationFilter::AbsoluteStart(at(1, 4)), Some(at(1, 4)))]
#[case(LocationFilter::AbsoluteRange { start: at(2, 1), end: at(1000, 0) }, Some(at(2, 1)))]
fn a_late_subscriber_misses_nothing(
    #[case] start: LocationFilter,
    #[case] first: Option<AbsoluteLocation>,
    #[values(Draft18, Draft22)] version: Version,
    #[values(0, 40)] lost_per_mille: u64,
) {
    let mut options = Options::new(version);
    let link = Link {
        lost_per_mille,
        ..Link::default()
    };
    (options.up, options.down) = (link, link);
    options
        .client
        .settings
        .buffering_thresholds
        .per_request_receive = 20_000;
    with_sessions(&options, async |simulation, client, server| {
        const PER_GROUP: u64 = 10;
        let stock = Arc::new(Stock::default());
        let runtime = simulation.dyn_runtime();
        let serve = stock.clone().serve(runtime.clone(), server.clone());
        runtime.spawn(Box::pin(async {
            let _ = serve.await;
        }));
        for number in 0..45 {
            stock.push(number / PER_GROUP, number % PER_GROUP, vec![0; 3000]);
        }
        let publish = async {
            for number in 45..100 {
                stock.push(number / PER_GROUP, number % PER_GROUP, vec![0; 3000]);
                simulation.runtime.sleep(ms(10)).await;
            }
            stock.finish();
        };
        let receive = async {
            simulation.runtime.sleep(ms(33)).await;
            let request = from_the_past(full_track_name("a"), start);
            let mut subscription = client.subscribe(request).await.unwrap();
            let received = collect(&mut subscription).await.unwrap();
            let largest = subscription.subscribe_ok().unwrap().largest.unwrap();
            assert!(
                at(4, 5) < largest && largest < at(9, 9),
                "it is late, but not too late"
            );
            (received, largest)
        };
        let ((), (received, largest)) = join(publish, receive).await;
        // The group of the largest object, and the one before.
        let first = first.unwrap_or(at(largest.group - 1, 0));
        let mut expected = stock.objects();
        expected.retain(|location, _| *location >= first);
        let locations = |objects: &BTreeMap<_, _>| objects.keys().copied().collect::<Vec<_>>();
        assert_eq!(locations(&received.objects), locations(&expected));
        assert!(received.objects == expected);
        // The past had a stream of its own.
        let count = |wants: fn(&TrackItem) -> bool| {
            received.others.iter().filter(|item| wants(item)).count()
        };
        assert_eq!(
            count(|item| matches!(item, TrackItem::BeginFill { update: None, .. })),
            1
        );
        assert_eq!(
            count(|item| matches!(item, TrackItem::EndOfFetch { .. })),
            1
        );
        assert_eq!(count(|item| matches!(item, TrackItem::Reset { .. })), 0);
        assert!(matches!(
            received.others.last(),
            Some(TrackItem::PublishDone(_))
        ));
        client.close().await;
    });
}

/// The same track in whole objects, from a subscription and from a FETCH.
#[rstest]
fn whole_objects_of_the_past_and_the_present(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    // Each object is larger than what may wait, so it always comes in pieces.
    options
        .client
        .settings
        .buffering_thresholds
        .per_request_receive = 5_000;
    with_sessions(&options, async |simulation, client, server| {
        let stock = Arc::new(Stock::default());
        let runtime = simulation.dyn_runtime();
        let serve = stock.clone().serve(runtime.clone(), server.clone());
        runtime.spawn(Box::pin(async {
            let _ = serve.await;
        }));
        let push = |number: u64| {
            let payload = vec![u8::try_from(number).unwrap(); 20_000];
            stock.push(number / 3, number % 3, payload);
        };
        (0..5).for_each(push);
        let request = from_the_past(full_track_name("a"), LocationFilter::None);
        let mut subscription = client.subscribe(request).await.unwrap();
        (5..9).for_each(push);
        stock.finish();

        let (mut past, mut live, mut last) = (BTreeMap::new(), BTreeMap::new(), None);
        while let Some(item) = subscription.next_object().await.unwrap() {
            if let ReceivedItem::Object(object) = &item {
                let objects = match object.origin {
                    ObjectOrigin::Fill => &mut past,
                    ObjectOrigin::Live => &mut live,
                    origin => panic!("{origin:?}"),
                };
                let location = at(object.header.group, object.header.id);
                objects.insert(location, object.payload.clone());
            }
            last = Some(item);
        }
        assert!(matches!(
            last,
            Some(ReceivedItem::Other(TrackItem::PublishDone(_)))
        ));
        let mut expected = stock.objects();
        assert!(past.keys().eq(expected.keys().take(5)), "{:?}", past.keys());
        assert!(live.keys().eq(expected.keys().skip(5)), "{:?}", live.keys());
        past.append(&mut live);
        assert!(past == expected);

        let mut fetch = client.fetch(groups(1, 2)).unwrap();
        let mut fetched = BTreeMap::new();
        while let Some(item) = fetch.next_object().await.unwrap() {
            match item {
                ReceivedItem::Object(object) => {
                    assert_eq!(object.origin, ObjectOrigin::Fetch);
                    let location = at(object.header.group, object.header.id);
                    fetched.insert(location, object.payload);
                }
                ReceivedItem::Other(
                    TrackItem::BeginFetch { .. } | TrackItem::EndOfFetch { .. },
                ) => {}
                item => panic!("{item:?}"),
            }
        }
        expected.retain(|location, _| location.group > 0);
        assert!(fetched == expected);
        client.close().await;
    });
}

/// 3.4: then there is no stream, and nobody waits for one.
#[rstest]
fn a_subscriber_before_the_first_object(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            let stock = Arc::new(Stock::default());
            let runtime = simulation.dyn_runtime();
            let serve = stock.clone().serve(runtime.clone(), server.clone());
            runtime.spawn(Box::pin(async {
                let _ = serve.await;
            }));
            let request = from_the_past(full_track_name("a"), LocationFilter::None);
            let mut subscription = client.subscribe(request).await.unwrap();
            for id in 0..5 {
                stock.push(0, id, vec![1; 10]);
            }
            stock.finish();
            let received = collect(&mut subscription).await.unwrap();
            assert_eq!(received.objects, stock.objects());
            let is_fill = |item: &TrackItem| matches!(item, TrackItem::BeginFill { .. });
            assert!(
                !received.others.iter().any(is_fill),
                "{:?}",
                received.others
            );
            client.close().await;
        },
    );
}

/// PUBLISH_DONE overtakes the data, which then takes much longer than anybody waits for a
/// stream that is missing.
#[rstest]
fn the_rest_of_a_track_on_a_slow_line(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.down.bits_per_second = 400_000;
    with_sessions(&options, async |simulation, client, server| {
        let stock = Arc::new(Stock::default());
        let runtime = simulation.dyn_runtime();
        let serve = stock.clone().serve(runtime.clone(), server.clone());
        runtime.spawn(Box::pin(async {
            let _ = serve.await;
        }));
        let request = from_the_past(full_track_name("a"), LocationFilter::None);
        let mut subscription = client.subscribe(request).await.unwrap();
        for group in 0..100 {
            stock.push(group, 0, vec![1; 3000]);
        }
        stock.finish();
        let received = collect(&mut subscription).await.unwrap();
        assert_eq!(received.objects.len(), 100);
        client.close().await;
    });
}

/// Several fills of one subscription, each for its update. Draft 18 cannot say that.
#[test]
fn fills_in_updates() {
    with_sessions(
        &Options::new(Draft22),
        async |simulation, client, server| {
            let ok = SubscribeOk::default().with_largest(at(5, 0));
            let request = SubscribeRequest::new(full_track_name("a")).with_params(
                SubscribeParameters::default().with_filter(LocationFilter::NextObject),
            );
            let (mut subscription, mut track) = subscribed(client, server, request, ok).await;
            let error = track.begin_fill(None).await.unwrap_err();
            assert!(
                matches!(error, Error::Api(_)),
                "nobody has asked: {error:?}"
            );
            let mut updates = track.take_updates().unwrap();
            for group in [3, 1] {
                let fill =
                    FillParameters::default().with_filter(LocationFilter::AbsoluteStartGroupEnd {
                        start: at(group, 0),
                        end_group: group,
                    });
                let params = RequestUpdateParameters::default().with_fill(fill);
                let publish = async {
                    let update = updates.next().await.unwrap().unwrap();
                    let update_id = update.request_id();
                    let ok = RequestUpdateOk::default().with_largest(at(5, 0));
                    update.accept(ok).unwrap();
                    let mut stream = track.begin_fill(Some(update_id)).await.unwrap();
                    let payload = Bytes::from_static(b"x");
                    stream.object(header(group, 0), payload).await.unwrap();
                    if group == 3 {
                        stream.end_of_fetch().unwrap();
                    } else {
                        // Otherwise the reset would overtake the begin of the stream.
                        simulation.runtime.sleep(ms(200)).await;
                        stream.reset(ResetStreamErrorCode::INTERNAL_ERROR).unwrap();
                    }
                };
                let (ok, ()) = join(subscription.request_update(params), publish).await;
                ok.unwrap();
            }
            let mut ends = Vec::new();
            while ends.len() < 2 {
                match subscription.next().await.unwrap().unwrap() {
                    TrackItem::BeginFill { update, .. } => assert!(update.is_some()),
                    TrackItem::EndOfFetch { .. } => ends.push(true),
                    TrackItem::Reset { .. } => ends.push(false),
                    _ => {}
                }
            }
            ends.sort_unstable();
            assert_eq!(ends, [false, true]);
            // The subscription goes on after both.
            let payload = Bytes::from_static(b"live");
            track
                .datagram(ObjectHeader::new(6, 0), payload, false)
                .unwrap();
            let item = subscription.next().await.unwrap();
            assert!(matches!(item, Some(TrackItem::Datagram { .. })), "{item:?}");
        },
    );
    with_sessions(&Options::new(Draft18), async |_, client, server| {
        let request = SubscribeRequest::new(full_track_name("a"));
        let ok = SubscribeOk::default();
        let (mut subscription, _track) = subscribed(client, server, request, ok).await;
        let params = RequestUpdateParameters::default().with_fill(FillParameters::default());
        let error = subscription.request_update(params).await.unwrap_err();
        let not_supported =
            |error: &moqt::proto::Error| matches!(error, moqt::proto::Error::NotSupported(_));
        assert!(
            matches!(&error, Error::Api(error) if not_supported(error)),
            "{error:?}"
        );
    });
}

// ---------------------------------------------------------------------------
// TRACK_STATUS, PUBLISH_STATE_NOTIFY and GOAWAY for one request

async fn next_status(session: &MoQTSession) -> IncomingRequest<TrackStatus> {
    match session.next_request().await.unwrap() {
        Some(Request::TrackStatus(request)) => request,
        other => panic!("{other:?}"),
    }
}

#[rstest]
fn the_status_of_a_track(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            let ask = || client.track_status(TrackStatus::new(full_track_name("a")));
            let answer = async {
                let request = next_status(server).await;
                assert_eq!(request.full_track_name, full_track_name("a"));
                let ok = TrackStatusOk::default().with_largest(at(7, 8));
                request.accept(ok).unwrap();
            };
            let (ok, ()) = join(ask(), answer).await;
            assert_eq!(ok.unwrap().largest, Some(at(7, 8)));

            let refuse = async { drop(next_status(server).await) };
            let (result, ()) = join(ask(), refuse).await;
            assert_eq!(code(&result.unwrap_err()), RequestErrorCode::NOT_SUPPORTED);

            // Nobody waits any more. The answer does no harm.
            assert!(give_up_after(1, ask()).await.is_none());
            let late = async {
                let request = next_status(server).await;
                simulation.runtime.sleep(ms(200)).await;
                request.accept(TrackStatusOk::default()).unwrap();
            };
            join(timeout(&simulation.runtime, ms(100), ask()), late).await;
        },
    );
}

#[rstest]
fn a_publisher_that_tells_of_a_change(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let request = SubscribeRequest::new(full_track_name("a"));
        let ok = SubscribeOk::default();
        let (mut subscription, mut track) = subscribed(client, server, request, ok).await;
        let notify = PublishStateNotify::default().with_largest(at(3, 4));
        let result = track.publish_state_notify(notify.clone());
        if version == Draft18 {
            // It does not have this message.
            assert!(matches!(result, Err(Error::Api(_))), "{result:?}");
            return;
        }
        result.unwrap();
        let mut notices = subscription.take_notices().unwrap();
        let expected = RequestNotice::PublishStateNotify(notify);
        assert_eq!(notices.next().await.unwrap(), Some(expected));
    });
}

/// Each side asks the other one to go on elsewhere, for each kind of request.
#[rstest]
fn a_goaway_for_one_request(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let request = SubscribeRequest::new(full_track_name("a"));
        let ok = SubscribeOk::default();
        let (mut subscription, mut track) = subscribed(client, server, request, ok).await;
        let (mut fetch, mut publisher) = fetched(client, server).await;
        fetch.fetch_ok().await.unwrap();

        let mut goaway = Goaway::default();
        subscription.goaway(goaway.clone()).unwrap();
        fetch.goaway(goaway.clone()).unwrap();
        for mut notices in [track.take_notices(), publisher.take_notices()].map(Result::unwrap) {
            let expected = RequestNotice::Goaway(goaway.clone());
            assert_eq!(notices.next().await.unwrap(), Some(expected));
        }

        goaway.new_session_uri = "moqt://other.test".to_owned();
        goaway.timeout = Some(SECOND);
        track.goaway(goaway.clone()).unwrap();
        publisher.goaway(goaway.clone()).unwrap();
        assert!(track.goaway(goaway.clone()).is_err(), "only once");
        for mut notices in [subscription.take_notices(), fetch.take_notices()].map(Result::unwrap) {
            let expected = RequestNotice::Goaway(goaway.clone());
            assert_eq!(notices.next().await.unwrap(), Some(expected));
        }
        // They do not go, so they are ended.
        let Some(TrackItem::PublishDone(done)) = subscription.next().await.unwrap() else {
            panic!("no PUBLISH_DONE");
        };
        assert_eq!(done.status_code, PublishDoneStatusCode::GOING_AWAY);
        let received = all(&mut fetch).await.unwrap();
        let end = received.others.last();
        let going_away = ResetStreamErrorCode::GOING_AWAY;
        assert!(
            matches!(end, Some(TrackItem::Reset { code, .. }) if *code == going_away),
            "{end:?}"
        );
        assert!(
            track
                .take_updates()
                .unwrap()
                .next()
                .await
                .unwrap()
                .is_none()
        );
    });
}
