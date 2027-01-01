//! The handles of a session, used in every order: dropped early, not read, many at a
//! time.

use std::net::SocketAddr;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::{
    BeginSubgroupOptions, Event, Goaway, ObjectHeader, PublishDone, PublishDoneStatusCode,
    PublishOk, PublishRequest, ReceivedItem, RequestError, RequestErrorCode, RequestUpdateOk,
    RequestUpdateParameters, ResetStreamErrorCode, SessionCloseErrorCode, SubgroupIdFormat,
    SubscribeOk, SubscribeRequest, TrackItem, TrackStatus, Version,
};
use moqt::{
    Error, IncomingRequest, MoQTSession, Request, Runtime, StreamPublisher, SubscriptionHandle,
    TrackPublisher,
};
use rstest::rstest;

use Version::{Draft18, Draft22};

use super::live::full_track_name;
use super::runtime::{TestRuntime, timeout};
use crate::simulation::{NO_PATH, Options, SERVER, STRIDE, Simulation, address};

const SECOND: Duration = Duration::from_secs(1);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn wants(name: &'static str) -> SubscribeRequest {
    SubscribeRequest::new(full_track_name(name))
}

pub fn header(group: u64, object: u64) -> ObjectHeader {
    let mut header = ObjectHeader::new(group, object);
    header.subgroup = Some(0);
    header
}

fn ended() -> PublishDone {
    PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "")
}

async fn next_subscribe(session: &MoQTSession) -> IncomingRequest<SubscribeRequest> {
    match session.next_request().await.unwrap() {
        Some(Request::Subscribe(request)) => request,
        other => panic!("{other:?}"),
    }
}

pub async fn begin(track: &mut TrackPublisher, group: u64) -> Result<StreamPublisher, Error> {
    let options = BeginSubgroupOptions::default();
    track
        .begin_subgroup(group, SubgroupIdFormat::Zero, None, options)
        .await
}

/// Both sides of a subscription.
pub async fn subscribed(
    client: &MoQTSession,
    server: &MoQTSession,
    name: &'static str,
) -> (SubscriptionHandle, TrackPublisher) {
    let accept = async {
        let request = next_subscribe(server).await;
        assert_eq!(request.full_track_name, full_track_name(name));
        request.accept(SubscribeOk::default()).unwrap()
    };
    let (subscription, track) = join(client.subscribe(wants(name)), accept).await;
    (subscription.unwrap(), track)
}

pub async fn join<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    let (mut a, mut b) = (pin!(a), pin!(b));
    let (mut first, mut second) = (None, None);
    std::future::poll_fn(|cx| {
        if first.is_none()
            && let Poll::Ready(result) = a.as_mut().poll(cx)
        {
            first = Some(result);
        }
        if second.is_none()
            && let Poll::Ready(result) = b.as_mut().poll(cx)
        {
            second = Some(result);
        }
        if first.is_some() && second.is_some() {
            return Poll::Ready(());
        }
        Poll::Pending
    })
    .await;
    (first.unwrap(), second.unwrap())
}

/// Polls the future so many times, and then drops it. `None`: it was not ready.
pub async fn give_up_after<T>(polls: usize, future: impl Future<Output = T>) -> Option<T> {
    let mut future = Box::pin(future);
    let mut left = polls;
    std::future::poll_fn(move |cx| {
        if left == 0 {
            return Poll::Ready(None);
        }
        left -= 1;
        match future.as_mut().poll(cx) {
            Poll::Ready(result) => Poll::Ready(Some(result)),
            Poll::Pending if left == 0 => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

pub fn code(error: &Error) -> RequestErrorCode {
    match error {
        Error::Request(error) => error.error_code,
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Requests

#[rstest]
fn answers_of_the_application(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    simulation.runtime.block_on(async {
        let reject = async {
            let request = next_subscribe(&server).await;
            let error = RequestError::new(RequestErrorCode::DOES_NOT_EXIST, "no such track");
            Request::Subscribe(request).reject(error).unwrap();
        };
        let (result, ()) = join(client.subscribe(wants("a")), reject).await;
        let error = result.unwrap_err();
        assert_eq!(code(&error), RequestErrorCode::DOES_NOT_EXIST);

        // Dropped is refused.
        let forget = async { drop(next_subscribe(&server).await) };
        let (result, ()) = join(client.subscribe(wants("b")), forget).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::NOT_SUPPORTED);
        let publish = client.publish(PublishRequest::new(full_track_name("c")));
        let forget = async { drop(server.next_request().await) };
        let (result, ()) = join(publish, forget).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::UNINTERESTED);

        // The session is as good as before.
        let _ = subscribed(&client, &server, "d").await;
    });
    drop((client, server));
    simulation.finish();
}

/// Each waiter has its own task so that waking just one cannot advance the others.
#[rstest]
fn closing_wakes_all_waiters(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    for _ in 0..2 {
        let requests = client.clone();
        runtime.spawn(Box::pin(async move {
            assert!(requests.next_request().await.unwrap().is_none());
        }));
        let events = client.clone();
        runtime.spawn(Box::pin(async move {
            assert!(events.next_event().await.unwrap().is_none());
        }));
    }
    runtime.run_for(ms(10));
    runtime.block_on(client.close());
    drop((client, server));
    simulation.finish();
}

/// Without a `MoQTSession`, nobody can fetch a request. What is open goes on.
#[rstest]
fn nobody_takes_requests_any_more(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    simulation.runtime.block_on(async {
        let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
        let clone = server.clone();
        let waiting = client.subscribe(wants("b"));
        let end = async {
            simulation.runtime.sleep(ms(100)).await;
            drop(server);
            simulation.runtime.sleep(ms(100)).await;
            drop(clone);
        };
        let (result, ()) = join(waiting, end).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::NOT_SUPPORTED);
        let result = client.subscribe(wants("c")).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::NOT_SUPPORTED);

        let payload = Bytes::from_static(b"still here");
        track
            .datagram(ObjectHeader::new(0, 0), payload, false)
            .unwrap();
        track.publish_done(ended()).unwrap();
        let item = subscription.next().await.unwrap();
        assert!(matches!(item, Some(TrackItem::Datagram { .. })));
        let item = subscription.next().await.unwrap();
        assert_eq!(item, Some(TrackItem::PublishDone(ended())));
        // That was the last handle, so the session has ended without an error.
        assert!(client.next_request().await.unwrap().is_none());
        assert!(client.next_event().await.unwrap().is_none());
    });
    drop(client);
    simulation.finish();
}

/// A request that its sender has cancelled is not fetched, and answering one does no
/// harm.
#[rstest]
fn requests_that_were_cancelled(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        assert!(
            timeout(runtime, ms(100), client.subscribe(wants("a")))
                .await
                .is_none()
        );
        runtime.sleep(ms(100)).await;
        let (subscription, _) = subscribed(&client, &server, "b").await;
        drop(subscription);

        let fetch = async {
            let request = next_subscribe(&server).await;
            runtime.sleep(ms(200)).await;
            request
        };
        let subscribe = timeout(runtime, ms(100), client.subscribe(wants("c")));
        let (result, request) = join(subscribe, fetch).await;
        assert!(result.is_none());
        let mut track = request.accept(SubscribeOk::default()).unwrap();
        let error = begin(&mut track, 0).await.unwrap_err();
        assert!(matches!(error, Error::DeliveryCancelled(_)), "{error:?}");
        let mut updates = track.take_updates().unwrap();
        assert!(updates.next().await.unwrap().is_none());
        drop(track);
        assert!(client.next_event().await_nothing(runtime).await);
        assert!(server.next_event().await_nothing(runtime).await);
    });
    drop((client, server));
    simulation.finish();
}

trait AwaitNothing {
    async fn await_nothing(self, runtime: &TestRuntime) -> bool;
}

impl<F: Future> AwaitNothing for F {
    /// It waits in vain.
    async fn await_nothing(self, runtime: &TestRuntime) -> bool {
        timeout(runtime, SECOND, self).await.is_none()
    }
}

#[rstest]
fn updates_and_their_answers(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
        let params = |priority| {
            let mut params = RequestUpdateParameters::default();
            params.priority = Some(priority);
            params
        };
        let mut updates = track.take_updates().unwrap();
        let accept = async |priority| {
            let update = updates.next().await.unwrap().unwrap();
            assert_eq!(update.params.priority, Some(priority));
            update.accept(RequestUpdateOk::default()).unwrap();
        };
        let mut accept = accept;
        let (ok, ()) = join(subscription.request_update(params(7)), accept(7)).await;
        ok.unwrap();
        // Nobody waits for this answer, and the next one is not mixed up with it.
        let update = give_up_after(1, subscription.request_update(params(8))).await;
        assert!(update.is_none());
        let both = async {
            accept(8).await;
            accept(9).await;
        };
        let (ok, ()) = join(subscription.request_update(params(9)), both).await;
        ok.unwrap();

        // An update that is dropped is refused, and that ends the subscription.
        let refuse = async { drop(updates.next().await) };
        let (result, ()) = join(subscription.request_update(params(10)), refuse).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::NOT_SUPPORTED);
        while subscription.next().await.unwrap_or(None).is_some() {}
        assert!(server.next_event().await_nothing(runtime).await);
        assert!(client.next_event().await_nothing(runtime).await);
    });
    drop((client, server));
    simulation.finish();
}

/// The publisher of a PUBLISH, too, can change it.
#[rstest]
fn a_publisher_that_updates(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    simulation.runtime.block_on(async {
        let accept = async {
            let Ok(Some(Request::Publish(request))) = server.next_request().await else {
                panic!("not the PUBLISH");
            };
            request.accept(PublishOk::default()).unwrap()
        };
        let publish = client.publish(PublishRequest::new(full_track_name("a")));
        let (track, mut subscription) = join(publish, accept).await;
        let mut track = track.unwrap();
        let update = track.request_update(RequestUpdateParameters::default());
        let mut updates = subscription.take_updates().unwrap();
        let accept = async {
            let update = updates.next().await.unwrap().unwrap();
            update.accept(RequestUpdateOk::default()).unwrap();
        };
        join(update, accept).await.0.unwrap();
        // Dropped: the subscriber learns that this is not the regular end.
        drop(track);
        let Some(TrackItem::PublishDone(done)) = subscription.next().await.unwrap() else {
            panic!("no PUBLISH_DONE");
        };
        assert_eq!(done.status_code, PublishDoneStatusCode::INTERNAL_ERROR);
        assert!(subscription.next().await.unwrap().is_none());
    });
    drop((client, server));
    simulation.finish();
}

// ---------------------------------------------------------------------------
// Streams

#[rstest]
fn objects_in_pieces_and_streams_that_end_early(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
        let mut stream = begin(&mut track, 0).await.unwrap();
        stream
            .begin_object(header(0, 0), 6, runtime.now())
            .await
            .unwrap();
        // It is no use to say more than the header has said.
        for piece in ["abc", "def"] {
            let piece = Bytes::from_static(piece.as_bytes());
            stream.object_payload(piece).await.unwrap();
        }
        let too_much = stream.object_payload(Bytes::from_static(b"g")).await;
        assert!(matches!(too_much, Err(Error::Api(_))));
        // An object without payload.
        stream.object(header(0, 1), Bytes::new()).await.unwrap();
        stream.subgroup_complete().unwrap();
        stream.end_of_subgroup().unwrap();

        let mut stream = begin(&mut track, 1).await.unwrap();
        stream
            .object(header(1, 0), Bytes::from_static(b"x"))
            .await
            .unwrap();
        runtime.sleep(ms(100)).await;
        let code = ResetStreamErrorCode::new(0x42);
        stream.reset(code).unwrap();
        let mut stream = begin(&mut track, 2).await.unwrap();
        stream
            .object(header(2, 0), Bytes::from_static(b"x"))
            .await
            .unwrap();
        runtime.sleep(ms(100)).await;
        drop(stream);
        track.publish_done(ended()).unwrap();

        let (mut payload, mut resets, mut objects) = (Vec::new(), Vec::new(), 0);
        while let Some(item) = subscription.next().await.unwrap() {
            match item {
                TrackItem::BeginObject { .. } => objects += 1,
                TrackItem::ObjectPayload { payload: p, .. } => payload.extend_from_slice(&p),
                TrackItem::Reset { code, .. } => resets.push(code),
                _ => {}
            }
        }
        assert_eq!((&payload[..], objects), (&b"abcdefxx"[..], 4));
        assert_eq!(resets, [code, ResetStreamErrorCode::CANCELLED]);
    });
    drop((client, server));
    simulation.finish();
}

/// What was written goes out when the application has forgotten everything.
#[rstest]
fn the_last_handle_ends_the_session(#[values(Draft18, Draft22)] version: Version) {
    const SIZE: usize = 300_000;
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    simulation.runtime.block_on(async {
        let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
        drop(server);
        let mut stream = begin(&mut track, 0).await.unwrap();
        stream
            .begin_object(header(0, 0), SIZE as u64, simulation.runtime.now())
            .await
            .unwrap();
        for _ in 0..3 {
            let payload = Bytes::from(vec![7; SIZE / 3]);
            stream.object_payload(payload).await.unwrap();
        }
        stream.end_of_subgroup().unwrap();
        track.publish_done(ended()).unwrap();

        let mut received = 0;
        while let Some(item) = subscription.next().await.unwrap() {
            if let TrackItem::ObjectPayload { payload, .. } = &item {
                received += payload.len();
            }
        }
        assert_eq!(received, SIZE);
        drop(subscription);
        assert!(client.next_event().await.unwrap().is_none());
    });
    drop(client);
    simulation.finish();
}

/// If the peer does not read, the session does not wait for it for ever.
#[rstest]
fn a_session_that_nobody_has_ends_at_last(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let (subscription, mut track) = subscribed(&client, &server, "a").await;
        drop(server);
        let mut stream = begin(&mut track, 0).await.unwrap();
        let payload = Bytes::from(vec![7; 3_000_000]);
        stream.object(header(0, 0), payload).await.unwrap();
        stream.end_of_subgroup().unwrap();
        track.publish_done(ended()).unwrap();
        let start = runtime.now();
        let _ = client.next_event().await;
        let took = runtime.now() - start;
        assert!(took > SECOND && took < 12 * SECOND, "{took:?}");
        drop(subscription);
    });
    drop(client);
    simulation.finish();
}

// ---------------------------------------------------------------------------
// Everything is dropped at every point

/// A session from its beginning to its end, with both sides in one future. It says how
/// far it has come.
async fn whole_session(simulation: &Simulation, step: &AtomicUsize) {
    const SIZE: usize = 80_000;
    let at = |number| step.store(number, Ordering::Relaxed);
    let (client, server) = join(simulation.connect(), simulation.accept()).await;
    let (client, server) = (client.unwrap(), server.unwrap().unwrap());
    at(1);
    let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
    at(2);
    let publish = async {
        let mut updates = track.take_updates().unwrap();
        let mut stream = begin(&mut track, 0).await.unwrap();
        for id in 0..2 {
            let payload = Bytes::from(vec![7; SIZE]);
            stream.object(header(0, id), payload).await.unwrap();
        }
        stream.end_of_subgroup().unwrap();
        let update = updates.next().await.unwrap().unwrap();
        update.accept(RequestUpdateOk::default()).unwrap();
        track.publish_done(ended()).unwrap();
    };
    let receive = async {
        let mut received = 0;
        while received < 2 * SIZE {
            let item = subscription.next().await.unwrap().unwrap();
            if let TrackItem::ObjectPayload { payload, .. } = item {
                received += payload.len();
            }
        }
        at(3);
        let params = RequestUpdateParameters::default();
        subscription.request_update(params).await.unwrap();
        while subscription.next().await.unwrap().is_some() {}
    };
    join(publish, receive).await;
    at(4);
    let mut goaway = Goaway::default();
    goaway.timeout = Some(SECOND);
    let other = async {
        let event = client.next_event().await.unwrap();
        assert!(matches!(event, Some(Event::Goaway(_))), "{event:?}");
        client.close().await;
    };
    let (result, ()) = join(server.goaway(goaway), other).await;
    result.unwrap();
    at(5);
}

/// All tasks end, whenever the application lets go, and the next session works.
#[rstest]
fn everything_can_be_dropped_at_every_await(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.up.delay = ms(5);
    options.down.delay = ms(5);
    let mut steps = [0; 6];
    let (mut polls, mut last_step) = (0, 0);
    for round in 0.. {
        // Most of them are in the second step.
        polls += if last_step == 2 {
            STRIDE
        } else {
            STRIDE.div_ceil(4)
        };
        let simulation = Simulation::new(&options);
        let step = AtomicUsize::new(0);
        let session = give_up_after(polls, whole_session(&simulation, &step));
        let result = simulation.runtime.block_on(session);
        last_step = step.into_inner();
        steps[last_step] += 1;
        if round % 20 == 10 {
            simulation.runtime.run_for(12 * SECOND);
            let step = AtomicUsize::new(0);
            let again = whole_session(&simulation, &step);
            simulation.runtime.block_on(again);
        }
        simulation.finish();
        if result.is_some() {
            break;
        }
    }
    // In real time, sessions differ, and a short step may be missed.
    assert!(
        STRIDE > 1 || steps.iter().all(|count| *count > 0),
        "{steps:?}"
    );
}

/// Writes are given up at different points. Those that were not ready have sent nothing, and the
/// other objects are there, each once and whole.
#[rstest]
fn a_write_that_is_given_up(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
        let publish = async {
            let mut stream = begin(&mut track, 0).await.unwrap();
            let mut accepted = Vec::new();
            for id in 0..60 {
                let payload = Bytes::from(vec![id as u8; 50_000]);
                let write = stream.object(header(0, id), payload);
                let result = if id % 3 == 0 {
                    Some(write.await)
                } else {
                    let polls = usize::try_from(id % 3).unwrap();
                    give_up_after(polls, write).await
                };
                if let Some(result) = result {
                    result.unwrap();
                    accepted.push(id);
                }
            }
            stream.end_of_subgroup().unwrap();
            track.publish_done(ended()).unwrap();
            accepted
        };
        let receive = async {
            let (mut objects, mut missing) = (Vec::new(), 0);
            loop {
                match subscription.next().await.unwrap().unwrap() {
                    TrackItem::BeginObject { header, length, .. } => {
                        assert_eq!((missing, length), (0, 50_000));
                        missing = length;
                        objects.push(header.id);
                    }
                    TrackItem::ObjectPayload { payload, .. } => {
                        let id = *objects.last().unwrap() as u8;
                        assert!(payload.iter().all(|byte| *byte == id));
                        missing -= payload.len() as u64;
                    }
                    TrackItem::PublishDone(_) => break,
                    TrackItem::Reset { .. } => panic!("an object was cut"),
                    _ => {}
                }
            }
            assert_eq!(missing, 0);
            objects
        };
        let (accepted, objects) = join(publish, receive).await;
        assert_eq!(objects, accepted);
        assert!(objects.len() < 60, "none was given up");
    });
    drop((client, server));
    simulation.finish();
}

// ---------------------------------------------------------------------------
// Many at a time

/// Publishes objects for as long as somebody wants them.
async fn publish_for_ever(mut track: TrackPublisher, per_group: u64, sent: Arc<AtomicUsize>) {
    for group in 0.. {
        let Ok(mut stream) = begin(&mut track, group).await else {
            return;
        };
        for id in 0..per_group {
            let payload = Bytes::from(vec![7; 20_000]);
            if stream.object(header(group, id), payload).await.is_err() {
                return;
            }
            sent.fetch_add(20_000, Ordering::Relaxed);
        }
        let _ = stream.end_of_subgroup();
    }
}

/// One subscriber reads nothing, and the others get everything. What waits for the slow
/// one is limited, by both sides.
#[rstest]
fn one_slow_reader_among_fast_ones(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.down.bits_per_second = 50_000_000;
    options.down.queue = 256 << 10;
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let mut tracks = Vec::new();
        for name in ["slow", "a", "b", "c"] {
            let (subscription, track) = subscribed(&client, &server, name).await;
            let sent = Arc::new(AtomicUsize::new(0));
            // Streams that nobody reads are given up, unless there are only a few.
            let per_group = if name == "slow" { 1000 } else { 1 };
            let publish = publish_for_ever(track, per_group, sent.clone());
            runtime.spawn(Box::pin(publish));
            tracks.push((subscription, sent));
        }
        let (slow, sent_to_slow) = tracks.remove(0);
        let mut received = Vec::new();
        for (mut subscription, _) in tracks {
            let count = Arc::new(AtomicUsize::new(0));
            received.push(count.clone());
            let inner = runtime.clone();
            runtime.spawn(Box::pin(async move {
                let until = inner.now() + 20 * SECOND;
                while inner.now() < until {
                    let item = subscription.next().await.unwrap();
                    if let Some(TrackItem::ObjectPayload { payload, .. }) = item {
                        count.fetch_add(payload.len(), Ordering::Relaxed);
                    }
                }
            }));
        }
        runtime.sleep(12 * SECOND).await;
        let at_half = sent_to_slow.load(Ordering::Relaxed);
        runtime.sleep(6 * SECOND).await;
        // It stands still. 256 KiB are in the handle, and the window of the stream is
        // 1 MiB. The rest is in the core of the publisher.
        assert_eq!(sent_to_slow.load(Ordering::Relaxed), at_half);
        assert!(at_half < 2 << 20, "{at_half}");
        for count in received {
            // A third of the link each, or nearly.
            let count = count.load(Ordering::Relaxed);
            assert!(count > 25_000_000, "{count}");
        }
        drop(slow);
        runtime.sleep(5 * SECOND).await;
    });
    drop((client, server));
    simulation.finish();
}

/// In order. Streams may overtake each other.
async fn groups_of(subscription: &mut SubscriptionHandle) -> Vec<u64> {
    let mut groups = Vec::new();
    while let Some(item) = subscription.next_object().await.unwrap() {
        if let ReceivedItem::Object(object) = item {
            groups.push(object.header.group);
        }
    }
    groups.sort_unstable();
    groups
}

/// Nobody reads one track, and it has a stream for each object. The peer may only open so many, but
/// the other track goes on.
#[rstest]
fn streams_that_nobody_reads(#[values(Draft18, Draft22)] version: Version) {
    const COUNT: u64 = 1500;
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let mut subscriptions = Vec::new();
        let done_at = Arc::new(Mutex::new(None));
        for name in ["unread", "read"] {
            let (subscription, mut track) = subscribed(&client, &server, name).await;
            subscriptions.push(subscription);
            let (inner, done_at) = (runtime.clone(), done_at.clone());
            runtime.spawn(Box::pin(async move {
                for group in 0..COUNT {
                    let mut stream = begin(&mut track, group).await.unwrap();
                    let payload = Bytes::from(vec![7; 3000]);
                    // The peer may have given it up.
                    if stream.object(header(group, 0), payload).await.is_ok() {
                        let _ = stream.end_of_subgroup();
                    }
                    inner.sleep(ms(5)).await;
                }
                track.publish_done(ended()).unwrap();
                if name == "read" {
                    *done_at.lock().unwrap() = Some(inner.now());
                }
            }));
        }
        let mut read = subscriptions.pop().unwrap();
        let mut unread = subscriptions.pop().unwrap();
        let groups = groups_of(&mut read).await;
        assert!(groups.into_iter().eq(0..COUNT));
        // It has not waited for the other one.
        let late = runtime.now() - done_at.lock().unwrap().unwrap();
        assert!(late < SECOND, "{late:?}");

        // The first ones are in the handle, and the last ones in the core.
        let groups = groups_of(&mut unread).await;
        assert_eq!((groups[0], *groups.last().unwrap()), (0, COUNT - 1));
        // How many are given up depends on the time that they wait. On `quiche` that is real time.
        assert!(
            (256..COUNT as usize).contains(&groups.len()),
            "{}",
            groups.len()
        );
    });
    drop((client, server));
    simulation.finish();
}

/// Together, the others may have more than the session has room for. The track that somebody reads
/// goes on nevertheless, and the session stays within its limit.
#[rstest]
fn one_track_is_read_and_a_hundred_are_not(#[values(Draft18, Draft22)] version: Version) {
    const LIMIT: usize = 4 << 20;
    const SIZE: usize = 16_000;
    const COUNT: u64 = 300;
    let mut options = Options::new(version);
    for link in [&mut options.up, &mut options.down] {
        link.bits_per_second = 1_000_000_000;
        link.queue = 1 << 20;
    }
    let settings = &mut options.client.settings;
    settings.buffering_thresholds.per_request_receive = 64 << 10;
    settings.buffering_thresholds.per_session_receive = LIMIT;
    settings.events.stats = true;
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let most = Arc::new(AtomicUsize::new(0));
        let (events, seen) = (client.clone(), most.clone());
        runtime.spawn(Box::pin(async move {
            while let Ok(Some(event)) = events.next_event().await {
                if let Event::Buffered { receive, .. } = event {
                    seen.fetch_max(receive, Ordering::Relaxed);
                }
            }
        }));
        let payload = Bytes::from(vec![7; SIZE]);
        let mut unread = Vec::new();
        for _ in 0..100 {
            let name = format!("unread {}", unread.len());
            let (subscription, mut track) = subscribed(&client, &server, name.leak()).await;
            unread.push(subscription);
            let payload = payload.clone();
            runtime.spawn(Box::pin(async move {
                let mut stream = begin(&mut track, 0).await.unwrap();
                // Until the session ends.
                for id in 0.. {
                    if stream.object(header(0, id), payload.clone()).await.is_err() {
                        break;
                    }
                }
            }));
        }
        let (mut read, mut track) = subscribed(&client, &server, "read").await;
        runtime.sleep(2 * SECOND).await;
        let start = runtime.now();
        let publish = async {
            let mut stream = begin(&mut track, 0).await.unwrap();
            for id in 0..COUNT {
                stream.object(header(0, id), payload.clone()).await.unwrap();
            }
            stream.end_of_subgroup().unwrap();
            track.publish_done(ended()).unwrap();
        };
        let receive = async {
            let mut received = 0;
            while let Some(item) = read.next().await.unwrap() {
                if let TrackItem::ObjectPayload { payload, .. } = item {
                    received += payload.len();
                }
            }
            received
        };
        let ((), received) = join(publish, receive).await;
        assert_eq!(received as u64, COUNT * SIZE as u64);
        let took = runtime.now() - start;
        assert!(took < 5 * SECOND, "{took:?}");
        println!("{took:?}, {} bytes", most.load(Ordering::Relaxed));
        // One more item of each stream.
        let most = most.load(Ordering::Relaxed);
        assert!((LIMIT..LIMIT + 101 * SIZE).contains(&most), "{most}");
        drop(unread);
        client.close().await;
    });
    drop((client, server));
    simulation.finish();
}

/// The session is over at once for everybody else, and what has come before can still be read.
#[rstest]
fn a_reader_that_is_later_than_the_end(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] by_peer: bool,
) {
    const SIZE: usize = 100_000;
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
        let mut stream = begin(&mut track, 0).await.unwrap();
        let payload = Bytes::from(vec![7; SIZE]);
        stream.object(header(0, 0), payload).await.unwrap();
        stream.end_of_subgroup().unwrap();
        runtime.sleep(SECOND).await;
        let start = runtime.now();
        if by_peer {
            server.close().await;
            assert!(client.next_event().await.unwrap().is_none());
        }
        client.close().await;
        assert!(client.next_request().await.unwrap().is_none());
        assert!(runtime.now() - start < SECOND);
        drop(client);
        runtime.sleep(SECOND).await;
        let mut received = 0;
        while let Ok(Some(item)) = subscription.next().await {
            if let TrackItem::ObjectPayload { payload, .. } = item {
                received += payload.len();
            }
        }
        assert_eq!(received, SIZE);
    });
    drop(server);
    simulation.finish();
}

/// As a relay has them: one transport, one task for each session.
#[test]
fn very_many_sessions_on_one_transport() {
    const COUNT: usize = 1000 / STRIDE;
    let mut options = Options::new(Draft22);
    for link in [&mut options.up, &mut options.down] {
        link.bits_per_second = 1_000_000_000;
        link.queue = 16 << 20;
    }
    options.client_versions = vec![Draft22, Draft18];
    let simulation = Simulation::new(&options);
    let runtime = simulation.runtime.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let (inner, count) = (runtime.clone(), accepted.clone());
    simulation.accept_all(move |session| {
        let session = session.unwrap();
        count.fetch_add(1, Ordering::Relaxed);
        inner.spawn(Box::pin(async move {
            while let Ok(Some(request)) = session.next_request().await {
                let Request::Subscribe(request) = request else {
                    panic!("{request:?}");
                };
                let mut track = request.accept(SubscribeOk::default()).unwrap();
                let mut stream = begin(&mut track, 0).await.unwrap();
                let payload = Bytes::from_static(b"hello");
                stream.object(header(0, 0), payload).await.unwrap();
                stream.end_of_subgroup().unwrap();
                track.publish_done(ended()).unwrap();
            }
        }));
    });
    let received = Arc::new(AtomicUsize::new(0));
    runtime.block_on(async {
        let mut sessions = Vec::new();
        for _ in 0..COUNT {
            sessions.push(simulation.connect().await.unwrap());
        }
        for session in &sessions {
            let (session, received) = (session.clone(), received.clone());
            runtime.spawn(Box::pin(async move {
                let mut subscription = session.subscribe(wants("a")).await.unwrap();
                while let Some(item) = subscription.next().await.unwrap() {
                    if let TrackItem::ObjectPayload { payload, .. } = item {
                        received.fetch_add(payload.len(), Ordering::Relaxed);
                    }
                }
            }));
        }
        runtime.sleep(10 * SECOND).await;
        assert_eq!(received.load(Ordering::Relaxed), 5 * COUNT);
        assert_eq!(accepted.load(Ordering::Relaxed), COUNT);
    });
    simulation.finish();
}

// ---------------------------------------------------------------------------
// The whole session

#[rstest]
fn a_server_that_goes_away(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let (mut subscription, track) = subscribed(&client, &server, "a").await;
        let mut goaway = Goaway::default();
        goaway.timeout = Some(5 * SECOND);
        // It goes on if nobody waits for it.
        assert!(give_up_after(1, server.goaway(goaway)).await.is_none());
        let event = client.next_event().await.unwrap();
        assert!(matches!(event, Some(Event::Goaway(_))), "{event:?}");
        track.publish_done(ended()).unwrap();
        while subscription.next().await.unwrap().is_some() {}
        assert!(client.next_request().await.unwrap().is_none());
        assert!(server.next_request().await.unwrap().is_none());
    });
    drop((client, server));
    simulation.finish();
}

/// What was published arrives, and then the end comes at once.
#[rstest]
fn a_server_that_drains(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let (mut subscription, mut track) = subscribed(&client, &server, "a").await;
        // It waits for this subscription, and nobody has to wait for it.
        assert!(give_up_after(1, server.drain()).await.is_none());
        let options = BeginSubgroupOptions::default();
        let stream = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options);
        let mut stream = stream.await.unwrap();
        stream
            .object(header(0, 0), vec![7; 50_000].into())
            .await
            .unwrap();
        stream.end_of_subgroup().unwrap();
        track.publish_done(ended()).unwrap();
        let start = runtime.now();
        let receive = async {
            let mut length = 0;
            while let Some(item) = subscription.next().await.unwrap() {
                if let TrackItem::ObjectPayload { payload, .. } = item {
                    length += payload.len();
                }
            }
            // No new requests.
            let status = client.track_status(TrackStatus::new(full_track_name("a")));
            assert!(status.await.is_err());
            assert!(client.next_request().await.unwrap().is_none());
            length
        };
        let (length, drained) = join(receive, server.drain()).await;
        assert_eq!(length, 50_000);
        drained.unwrap();
        let time = runtime.now() - start;
        assert!(time < SECOND, "{time:?}");
    });
    drop((client, server));
    simulation.finish();
}

#[rstest]
fn a_client_that_does_not_go(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    simulation.runtime.block_on(async {
        let (subscription, _track) = subscribed(&client, &server, "a").await;
        let mut goaway = Goaway::default();
        goaway.timeout = Some(5 * SECOND);
        let error = server.goaway(goaway).await.unwrap_err();
        let timeout = SessionCloseErrorCode::GOAWAY_TIMEOUT;
        assert!(matches!(error, Error::Closed { code, .. } if code == timeout));
        drop(subscription);
    });
    drop((client, server));
    simulation.finish();
}

/// Datagrams do not wait for streams. So the end of the track comes after the last one, if
/// the network keeps the order.
#[rstest]
fn the_end_of_a_track_of_datagrams(#[values(Draft18, Draft22)] version: Version) {
    const COUNT: u64 = 5;
    let mut options = Options::new(version);
    options.down.bits_per_second = 1_000_000; // So that packets do not arrive together.
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    simulation.runtime.block_on(async {
        for name in ["a", "b"] {
            let (mut subscription, mut track) = subscribed(&client, &server, name).await;
            for id in 0..COUNT {
                simulation.runtime.sleep(ms(20)).await;
                let payload = Bytes::from(vec![0; 1000]);
                let header = ObjectHeader::new(0, id);
                track.datagram(header, payload, id == COUNT - 1).unwrap();
            }
            track.publish_done(ended()).unwrap();
            for _ in 0..COUNT {
                let item = subscription.next().await.unwrap();
                assert!(matches!(item, Some(TrackItem::Datagram { .. })), "{item:?}");
            }
            let item = subscription.next().await.unwrap();
            assert_eq!(item, Some(TrackItem::PublishDone(ended())));
        }
    });
    drop((client, server));
    simulation.finish();
}

/// SET-5, SET-8: the server gets both from the URI of the client.
#[rstest]
#[case("moqt://relay.test:4433/a/b?c=d#e", "relay.test:4433", "/a/b?c=d")]
#[case("moqt://relay.test:4433", "relay.test:4433", NO_PATH)]
fn the_uri_reaches_the_server(
    #[values(Draft18, Draft22)] version: Version,
    #[case] uri: &'static str,
    #[case] authority: &str,
    #[case] path: &str,
) {
    let mut options = Options::new(version);
    options.uri = uri;
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    let setup = server.peer_setup();
    assert_eq!(setup.authority.as_deref(), Some(authority));
    assert_eq!(setup.path.as_deref(), Some(path));
    let setup = client.peer_setup();
    assert_eq!((&setup.authority, &setup.path), (&None, &None));
    drop((client, server));
    simulation.finish();
}

/// What the application has set counts more than the URI.
#[rstest]
fn a_path_of_the_application(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.client.setup.path = Some("/mine".to_owned());
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    assert_eq!(server.peer_setup().path.as_deref(), Some("/mine"));
    drop((client, server));
    simulation.finish();
}

/// They are found before anything is sent.
#[test]
fn mistakes_of_the_application() {
    let mut options = Options::new(Draft22);
    let error = |options: &Options, addr: SocketAddr| {
        let mut simulation = Simulation::new(options);
        simulation.server_address = addr;
        let result = simulation.runtime.block_on(simulation.connect());
        assert_eq!(simulation.up(|up| up.next_arrival()), None);
        simulation.finish();
        result.unwrap_err()
    };
    let right = address(SERVER);
    options.uri = "https://relay.test";
    assert!(matches!(error(&options, right), Error::InvalidUri(_)));
    options = Options::new(Draft22);
    let wrong = address("[2001:db8::1]:4433"); // The socket has IPv4.
    assert!(matches!(error(&options, wrong), Error::Transport(_)));
    options = Options::new(Draft22);
    options.client.setup.path = Some("no slash".to_owned());
    assert!(matches!(error(&options, right), Error::Api(_)));
}

#[rstest]
fn statistics_come_as_events(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.server.settings.events.stats = true;
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    let ids = Mutex::new(Vec::new());
    simulation.runtime.block_on(async {
        let (subscription, track) = subscribed(&client, &server, "a").await;
        let event = server.next_event().await.unwrap().unwrap();
        assert!(matches!(event, Event::PublisherStats { .. }), "{event:?}");
        ids.lock().unwrap().push(track.request_id());
        assert_ne!(subscription.request_id(), track.request_id());
    });
    drop((client, server));
    simulation.finish();
}
