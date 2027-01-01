//! The driver and the task of the transport, when the runtime or the socket makes
//! trouble.

use std::future::poll_fn;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::{
    BeginSubgroupOptions, ObjectHeader, PublishDone, PublishDoneStatusCode, SubgroupIdFormat,
    SubscribeOk, SubscribeRequest, TrackItem, Version,
};
use moqt::{Config, Error, MoQTSession, Request, Runtime, SubscriptionHandle, Transport};
use rstest::rstest;

use super::handle_tests::join;
use super::live::full_track_name;
use super::runtime::{Either, Slot, select, timeout};
use crate::simulation::{
    CLIENT, LONG, Options, Reason, SERVER, SLACK, Simulation, URI, address, impatient, reason,
    small_windows,
};

const SIZE: usize = 200_000;
const SECOND: Duration = Duration::from_secs(1);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// Answers each subscription with one large object.
pub async fn publish(session: MoQTSession) {
    while let Ok(Some(request)) = session.next_request().await {
        let Request::Subscribe(request) = request else {
            panic!("{request:?}");
        };
        let mut track = request.accept(SubscribeOk::default()).unwrap();
        let options = BeginSubgroupOptions::default();
        let begin = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options);
        let mut stream = begin.await.unwrap();
        let mut header = ObjectHeader::new(0, 0);
        header.subgroup = Some(0);
        let payload = Bytes::from(vec![7; SIZE]);
        stream.object(header, payload).await.unwrap();
        stream.end_of_subgroup().unwrap();
        let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
        track.publish_done(done).unwrap();
    }
}

fn wants_one() -> SubscribeRequest {
    SubscribeRequest::new(full_track_name("one"))
}

async fn receive(mut subscription: SubscriptionHandle) {
    let mut received = 0;
    while let Some(item) = subscription.next().await.unwrap() {
        if let TrackItem::ObjectPayload { payload, .. } = item {
            received += payload.len();
        }
    }
    assert_eq!(received, SIZE);
}

/// The simulation, and the session of the client. The one of the server publishes.
fn start(options: &Options) -> (Simulation, MoQTSession) {
    let simulation = Simulation::new(options);
    let (client, server) = simulation.sessions();
    simulation.runtime.spawn(Box::pin(publish(server)));
    (simulation, client)
}

/// Everything ends, too: `finish` waits for all tasks.
#[rstest]
fn a_socket_that_is_often_busy(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let mut options = Options::new(version);
    (options.client_transport, options.server_transport) = (impatient, impatient);
    let simulation = Simulation::new(&options);
    simulation.runtime.world().block_every = Some(5);
    let (client, server) = simulation.sessions();
    let runtime = simulation.runtime.clone();
    runtime.spawn(Box::pin(publish(server)));
    runtime.block_on(async {
        // Much longer than the connection lives if nobody cares for it.
        runtime.sleep(LONG).await;
        let start = runtime.now();
        let subscription = client.subscribe(wants_one()).await.unwrap();
        // A peer that is gone says nothing about the others.
        runtime.world().error = Some((address(CLIENT), io::ErrorKind::ConnectionReset));
        receive(subscription).await;
        // A few round trips, and nobody waits for a timer that does not come.
        let took = runtime.now() - start;
        assert!(took > ms(80) && took < ms(700) + SLACK, "{took:?}");
        client.close().await;
    });
    assert!(runtime.world().times_blocked > 10);
    drop(client);
    simulation.finish();
}

/// GSO and GRO: a system call for each packet would be slow.
#[rstest]
fn packets_go_in_batches(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let mut options = Options::new(version);
    // So fast that packets arrive at the same time.
    options.down.bits_per_second = 100_000_000_000_000;
    let (simulation, client) = start(&options);
    simulation.runtime.block_on(async {
        receive(client.subscribe(wants_one()).await.unwrap()).await;
        client.close().await;
    });
    let (sent, received) = {
        let world = simulation.runtime.world();
        (world.batches_sent, world.batches_received)
    };
    assert!(sent > 10 && received > 10, "{sent} {received}");
    drop(client);
    simulation.finish();
}

#[test]
fn an_error_of_the_socket_reaches_the_application() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let (client, server) = simulation.sessions();
    let runtime = simulation.runtime.clone();
    runtime.world().error = Some((address(CLIENT), io::ErrorKind::PermissionDenied));
    runtime.block_on(async {
        // Now the task looks that has the socket of the client.
        let error = client.subscribe(wants_one()).await.unwrap_err();
        assert_eq!(reason(&error), Reason::SocketFailed);
        assert!(client.next_request().await.is_err());
        assert!(client.next_event().await.is_err());
        client.close().await; // Nobody can be told, and nobody waits for that.
        assert!(simulation.client.accept().await.is_none());
        assert!(simulation.connect().await.is_err());
        // The server finds out later.
        let error = server.next_event().await.unwrap_err();
        assert!(matches!(error, Error::Transport(_)));
    });
    drop((client, server));
    simulation.finish();
}

/// As when a runtime shuts down.
#[test]
fn nobody_waits_for_a_task_that_is_gone() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let (client, server) = simulation.sessions();
    simulation.runtime.drop_tasks();
    simulation.runtime.block_on(async {
        assert!(client.next_request().await.is_err());
        assert!(server.next_event().await.is_err());
        assert!(client.subscribe(wants_one()).await.is_err());
        client.close().await;
        assert!(simulation.server.accept().await.is_none());
        assert!(simulation.connect().await.is_err());
    });
    drop((client, server));
    simulation.finish();
}

#[test]
fn a_panic_of_the_application_does_not_end_the_session() {
    let (simulation, client) = start(&Options::new(Version::Draft22));
    let result = catch_unwind(AssertUnwindSafe(|| {
        client.with(|_, _| panic!("a mistake of the application"))
    }));
    assert!(result.is_err());
    simulation.runtime.block_on(async {
        receive(client.subscribe(wants_one()).await.unwrap()).await;
    });
    drop(client);
    simulation.finish();
}

/// A full session stops the peer. When the application reads again, the peer has to
/// know at once.
#[test]
fn reading_lets_the_peer_go_on() {
    let mut options = Options::new(Version::Draft22);
    options.client.subscription_receive = 20_000;
    let thresholds = &mut options.client.settings.buffering_thresholds;
    thresholds.per_stream_receive = 20_000;
    options.client_transport = small_windows;
    let (simulation, client) = start(&options);
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let subscription = client.subscribe(wants_one()).await.unwrap();
        runtime.sleep(5 * SECOND).await;
        let start = runtime.now();
        receive(subscription).await;
        let took = runtime.now() - start;
        assert!(took < ms(800) + SLACK, "{took:?}");
    });
    drop(client);
    simulation.finish();
}

/// QUIC may give the number of a connection that has ended to the next one.
#[test]
fn connections_come_and_go() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let runtime = simulation.runtime.clone();
    for round in 0..4 {
        let (client, server) = simulation.sessions();
        runtime.spawn(Box::pin(publish(server)));
        runtime.block_on(async {
            receive(client.subscribe(wants_one()).await.unwrap()).await;
            client.close().await;
        });
        drop(client);
        if round % 2 == 0 {
            runtime.run_for(10 * SECOND); // The last one is forgotten.
        }
    }
    simulation.finish();
}

#[test]
fn a_packet_of_an_unknown_quic_version_gets_an_answer() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let runtime = &simulation.runtime;
    let other = address("192.0.2.3:1234");
    let mut contents = vec![0xc0, 0x1a, 0x2a, 0x3a, 0x4a];
    for _ in 0..2 {
        contents.push(8); // A connection ID.
        contents.extend([7; 8]);
    }
    contents.resize(1200, 0);
    let answer = runtime.block_on(async {
        let socket = runtime.socket(other);
        socket.send(address(SERVER), &contents);
        socket.receive().await
    });
    assert_eq!(answer[1..5], [0; 4], "version negotiation");
    simulation.finish();
}

/// A client that gives up is no connection for the server. Neither is one that the
/// application has not accepted, when the server closes.
#[test]
fn a_connection_that_nobody_accepts() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let runtime = simulation.runtime.clone();
    let (server, closer) = (simulation.server.clone(), runtime.clone());
    runtime.spawn(Box::pin(async move {
        closer.sleep(SECOND).await;
        moqt::Transport::close(&*server);
    }));
    let start = runtime.now();
    let result = runtime.block_on(simulation.connect());
    assert!(matches!(result, Err(Error::Transport(_))));
    let took = runtime.now() - start;
    assert!(took >= SECOND && took < 2 * SECOND, "{took:?}");
    simulation.finish();
}

#[test]
fn the_transport_goes_on_until_its_last_connection_has_ended() {
    let mut options = Options::new(Version::Draft22);
    (options.client_transport, options.server_transport) = (impatient, impatient);
    let (simulation, client) = start(&options);
    let runtime = simulation.runtime.clone();
    drop(simulation);
    runtime.block_on(async {
        runtime.sleep(LONG).await;
        receive(client.subscribe(wants_one()).await.unwrap()).await;
    });
    drop(client);
    runtime.finish();
}

/// Also those that nobody has accepted yet count, and none that has ended.
#[test]
fn a_limit_on_the_number_of_clients() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let runtime = simulation.runtime.clone();
    simulation.server.set_max_connections(1);
    for _ in 0..3 {
        runtime.block_on(async {
            // It counts as soon as the application has it, also before its handshake.
            let mut first = pin!(simulation.connect());
            let accepted = poll_fn(|cx| simulation.server.poll_incoming(cx));
            let Either::Second(accepted) = select(first.as_mut(), accepted).await else {
                panic!("nobody has accepted it");
            };
            let server = simulation.server.clone();
            let next = Arc::new(Slot::default());
            let same = next.clone();
            runtime.spawn(Box::pin(async move { same.set(server.accept().await) }));
            let start = runtime.now();
            let second = simulation.connect().await;
            assert!(matches!(second, Err(Error::Transport(_))));
            assert!(runtime.now() - start < SECOND);
            drop(accepted);
            assert!(first.await.is_err());

            // There is room again.
            let third = simulation.connect();
            assert!(timeout(&runtime, SECOND, third).await.is_none());
            drop(next.get().await.unwrap());
            runtime.sleep(10 * SECOND).await;
        });
    }
    simulation.finish();
}

#[test]
fn a_connection_that_is_dropped_tells_its_peer() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let (server, runtime) = (simulation.server.clone(), simulation.runtime.clone());
    runtime.spawn(Box::pin(async move { drop(server.accept().await) }));
    let start = runtime.now();
    assert!(runtime.block_on(simulation.connect()).is_err());
    assert!(runtime.now() - start < SECOND);
    simulation.finish();
}

/// QUIC gives its number to the next connection.
#[test]
fn a_connection_that_is_dropped_long_after_its_end() {
    let mut options = Options::new(Version::Draft22);
    options.client_transport = impatient;
    let simulation = Simulation::new(&options);
    let runtime = simulation.runtime.clone();
    let nowhere = address("192.0.2.99:4433");
    let uri = URI.parse().unwrap();
    let mut lost = simulation.client.connect(nowhere, &uri).unwrap();
    let result = runtime.block_on(poll_fn(|cx| lost.poll_connected(cx)));
    assert!(result.is_err());

    let (client, server) = simulation.sessions();
    runtime.spawn(Box::pin(publish(server)));
    drop(lost);
    runtime.block_on(async {
        receive(client.subscribe(wants_one()).await.unwrap()).await;
        client.close().await;
    });
    drop(client);
    simulation.finish();
}

/// They share what the library tells one of them.
#[test]
fn several_tasks_accept() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let runtime = simulation.runtime.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let (server, same) = (simulation.server.clone(), simulation.dyn_runtime());
        let accepted = accepted.clone();
        runtime.spawn(Box::pin(async move {
            while let Some(connection) = server.accept().await {
                accepted.fetch_add(1, Ordering::Relaxed);
                let session = MoQTSession::accept(same.clone(), connection, Config::default());
                publish(session.await.unwrap()).await;
            }
        }));
    }
    runtime.block_on(async {
        let mut clients = Vec::new();
        for _ in 0..3 {
            // Each keeps the task that has accepted it.
            clients.push(simulation.connect().await.unwrap());
        }
        for client in clients {
            receive(client.subscribe(wants_one()).await.unwrap()).await;
            client.close().await;
        }
    });
    assert_eq!(accepted.load(Ordering::Relaxed), 3);
    simulation.finish(); // All of them learn that it is closed.
}

/// QUIC finds out what the path can take. This session does nothing but send datagrams,
/// so nothing else wakes its task.
#[test]
fn datagrams_grow_with_the_path() {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let (client, server) = simulation.sessions();
    let runtime = simulation.runtime.clone();
    runtime.block_on(async {
        let accept = async {
            let Ok(Some(Request::Subscribe(request))) = server.next_request().await else {
                panic!("no request");
            };
            request.accept(SubscribeOk::default()).unwrap()
        };
        let (subscription, mut track) = join(client.subscribe(wants_one()), accept).await;
        let mut subscription = subscription.unwrap();
        runtime.sleep(5 * SECOND).await;
        let large = |id| (ObjectHeader::new(0, id), Bytes::from(vec![7; 1300]));
        let (header, payload) = large(0);
        let _ = track.datagram(header, payload, false); // Not before it knows.
        runtime.sleep(SECOND).await;
        let (header, payload) = large(1);
        track.datagram(header, payload, true).unwrap();
        let item = subscription.next().await.unwrap();
        assert!(matches!(item, Some(TrackItem::Datagram { .. })), "{item:?}");
    });
    drop((client, server));
    simulation.finish();
}
