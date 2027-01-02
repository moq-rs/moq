//! That sessions work over a real transport, from the handshake to the end.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::Version;
use moqt::proto::code::{PublishDoneStatusCode, ResetStreamErrorCode, SessionCloseErrorCode};
use moqt::proto::message::{PublishDone, PublishOk, PublishRequest, SubscribeOk, SubscribeRequest};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqt::{Error, Request, Runtime, Transport};
use rstest::rstest;

use Version::{Draft18, Draft22};

use super::live::{Show, Track, full_track_name};
use super::network::{Link, Rng};
use super::runtime::{Slot, timeout};
use crate::simulation::{
    Options, Reason, SERVER_CHOOSES_VERSION, SLACK, STRIDE, Simulation, few_streams, impatient,
    no_datagrams, reason,
};

const SECOND: Duration = Duration::from_secs(1);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

// ---------------------------------------------------------------------------
// Data

#[rstest]
fn a_live_track_plays(#[values(Draft18, Draft22)] version: Version) {
    let options = Options::new(version);
    let track = Track::new("video", 128, 2_000, 25);
    let report = Show::run(&options, &[track], 5 * SECOND);
    assert_eq!(report.made["video"], 125);
    assert_eq!(report.arrivals["video"].len(), 125);
    let done = report.done["video"];
    assert_eq!(done, PublishDoneStatusCode::TRACK_ENDED);
    assert!(report.latency("video", 99) < ms(60) + SLACK);
}

#[rstest]
fn a_link_that_loses_packets_loses_no_objects(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    let link = Link {
        lost_per_mille: 50,
        ..Link::default()
    };
    (options.up, options.down) = (link, link);
    let track = Track::new("video", 128, 2_000, 25);
    let report = Show::run(&options, &[track], 5 * SECOND);
    assert_eq!(report.arrivals["video"].len(), 125);
    assert!(report.lost_packets > 20);
}

/// Each of them is larger than every buffer and window on the way.
#[rstest]
fn large_objects_arrive_whole(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.down.bits_per_second = 100_000_000;
    options.down.queue = 256 << 10;
    let track = Track::new("large", 128, 40_000, 1); // 5 MB
    let report = Show::run(&options, &[track], 3 * SECOND);
    assert_eq!(report.arrivals["large"].len(), 3);
    assert!(report.latency("large", 100) < 2 * SECOND);
}

/// Every object has a stream of its own, and the peer allows two at a time. So a
/// new one has to wait until an old one has ended.
#[rstest]
fn streams_wait_for_credit(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.client_transport = few_streams;
    let mut track = Track::new("video", 128, 200, 20);
    track.objects_per_group = 1;
    let report = Show::run(&options, &[track], 3 * SECOND);
    assert_eq!(report.arrivals["video"].len(), 60);
    // It would be 21 ms with enough streams.
    assert!(report.latency("video", 50) < ms(100) + SLACK);
}

#[rstest]
fn the_publisher_learns_what_has_arrived(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.server.settings.events.delivery = true;
    let track = Track::new("video", 128, 2_000, 25);
    let report = Show::run(&options, &[track], 5 * SECOND);
    let mut streams: Vec<_> = report.delivered.iter().map(|(_, id, _)| id.0).collect();
    streams.sort_unstable();
    assert_eq!(streams, [0, 1, 2, 3, 4]); // One for each group, each once.
    for (_, _, latency) in &report.delivered {
        // There and back.
        assert!((ms(40)..ms(120) + SLACK).contains(latency), "{latency:?}");
    }
}

/// What nobody reads fills the buffers of both sides, and then the publisher has to
/// wait. All the rest goes on.
#[rstest]
fn a_paused_track_does_not_hold_up_the_others(#[values(Draft18, Draft22)] version: Version) {
    let options = Options::new(version);
    let mut paused = Track::new("paused", 0, 5_000, 25);
    paused.objects_per_group = 1000; // One stream.
    let tracks = [paused, Track::new("other", 128, 1_000, 25)];
    let show = Show::begin(&options, &tracks, 6 * SECOND);
    show.play_until(ms(500));
    show.pause("paused");
    let before = show.arrived("paused");
    show.play_until(5 * SECOND);
    assert_eq!(show.arrived("paused"), before);
    assert!(show.arrived("other") > 120);
    let sent = show.simulation.down(|down| down.delivered_bytes);
    // The objects made so far have 3.75 MB. The window of a stream is 1 MiB, and the
    // handle takes 256 KiB.
    assert!(sent < 2_500_000, "{sent}");

    show.resume("paused");
    show.play();
    let report = show.finish();
    assert_eq!(report.arrivals["paused"].len(), 150);
    assert_eq!(report.arrivals["other"].len(), 150);
    assert!(report.latency("other", 80) < ms(60) + SLACK);
}

/// Data that fills all windows of a stream, and is not read until it is too old. The
/// reset has to come through, or the streams would be lost for the other track.
#[rstest]
fn a_reset_gets_past_unread_data(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.client_transport = few_streams;
    let mut paused = Track::new("paused", 128, 5_000, 25);
    paused.objects_per_group = 50; // 1.25 MB in 2 seconds.
    paused.params.object_delivery_timeout = Some(ms(200));
    let mut other = Track::new("other", 128, 500, 25);
    other.begin = 5 * SECOND;
    let show = Show::begin(&options, &[paused, other], 9 * SECOND);
    show.pause("paused");
    show.play_until(10 * SECOND);
    assert_eq!(show.arrived("paused"), 0);
    assert_eq!(show.arrived("other"), 100);
    show.resume("paused"); // Or its reader would never end.
    show.finish();
}

/// The publisher has to wait for the application, and goes on as soon as that reads.
#[rstest]
fn an_application_that_reads_late(#[values(Draft18, Draft22)] version: Version) {
    let options = Options::new(version);
    let mut track = Track::new("video", 128, 4_000, 25);
    track.objects_per_group = 1000;
    let show = Show::begin(&options, &[track], 5 * SECOND);
    show.pause("video");
    show.play_until(8 * SECOND);
    let sent = show.simulation.down(|down| down.delivered_bytes);
    assert!(sent < 1_600_000, "{sent}"); // Of 2.5 MB.
    show.resume("video");
    show.play();
    // 1.5 MB at 10 Mbit/s, and nobody waited for a timer.
    let report = show.finish();
    assert_eq!(report.arrivals["video"].len(), 125);
    let last = report.arrivals["video"].last().unwrap();
    assert!(last.made_at + last.latency < 10 * SECOND, "{last:?}");
}

/// What the peer knows to have arrived is not lost when it closes, however much the application has
/// left unread by then.
#[rstest]
fn an_application_that_reads_after_the_end(#[values(Draft18, Draft22)] version: Version) {
    const SIZE: usize = 400_000; // The session takes 256 KiB, and then stops reading.
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let runtime = simulation.runtime.clone();
    let publish = async move {
        let Ok(Some(Request::Subscribe(request))) = server.next_request().await else {
            panic!("not the subscription");
        };
        let mut track = request.accept(SubscribeOk::default()).unwrap();
        for group in 0..3 {
            let options = BeginSubgroupOptions::default();
            let begin = track.begin_subgroup(group, SubgroupIdFormat::Zero, None, options);
            let mut stream = begin.await.unwrap();
            for id in 0..2 {
                let header = ObjectHeader::new(group, id).with_subgroup(0);
                let payload = Bytes::from(vec![7; SIZE]);
                stream.object(header, payload).await.unwrap();
            }
            stream.end_of_subgroup().unwrap();
        }
        let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
        track.publish_done(done).unwrap();
        runtime.sleep(5 * SECOND).await; // It takes 2 seconds.
        server.close().await;
    };
    simulation.runtime.spawn(Box::pin(publish));
    simulation.runtime.block_on(async {
        let request = SubscribeRequest::new(full_track_name("video"));
        let mut subscription = client.subscribe(request).await.unwrap();
        simulation.runtime.sleep(8 * SECOND).await;
        let (mut received, mut ended) = (0, 0);
        while let Some(item) = subscription.next().await.unwrap() {
            match item {
                TrackItem::ObjectPayload { payload, .. } => received += payload.len(),
                TrackItem::EndOfSubgroup { .. } => ended += 1,
                TrackItem::Reset { .. } => panic!("{item:?} after {received} bytes"),
                _ => {}
            }
        }
        assert_eq!((received, ended), (6 * SIZE, 3));
    });
    drop(client);
    simulation.finish();
}

/// The subscriber has enough of it in the middle of a large object.
#[rstest]
fn a_cancelled_subscription_sends_no_more_data(#[values(Draft18, Draft22)] version: Version) {
    const SIZE: usize = 500_000; // It would take 400 ms.
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let code = ResetStreamErrorCode::new(0x42);
    let publish = async move {
        let Ok(Some(Request::Subscribe(request))) = server.next_request().await else {
            panic!("not the subscription");
        };
        let mut track = request.accept(SubscribeOk::default()).unwrap();
        let options = BeginSubgroupOptions::default();
        let begin = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options);
        let mut stream = begin.await.unwrap();
        let payload = Bytes::from(vec![7; SIZE]);
        for id in 0.. {
            let header = ObjectHeader::new(0, id).with_subgroup(0);
            if let Err(error) = stream.object(header, payload.clone()).await {
                let mut updates = track.take_updates().unwrap();
                assert_eq!(updates.next().await.unwrap().map(drop), None);
                return error;
            }
        }
        unreachable!()
    };
    let cancelled = Arc::new(Slot::default());
    let result = cancelled.clone();
    simulation
        .runtime
        .spawn(Box::pin(async move { result.set(publish.await) }));
    simulation.runtime.block_on(async {
        let request = SubscribeRequest::new(full_track_name("video"));
        let mut subscription = client.subscribe(request).await.unwrap();
        loop {
            let item = subscription.next().await.unwrap().unwrap();
            if matches!(item, TrackItem::ObjectPayload { .. }) {
                break;
            }
        }
        subscription.unsubscribe(code);
        let error = cancelled.get().await;
        assert!(
            matches!(error, Error::DeliveryCancelled(c) if c == code),
            "{error:?}"
        );
    });
    simulation.runtime.run_for(5 * SECOND);
    let bytes = simulation.down(|down| down.delivered_bytes);
    assert!(bytes < SIZE as u64 / 2, "{bytes}");
    drop(client);
    simulation.finish();
}

/// A track in the other direction, with datagrams.
#[rstest]
fn a_client_publishes(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
    let last = done.clone();
    simulation.runtime.spawn(Box::pin(async move {
        let request = PublishRequest::new(full_track_name("mine"));
        let mut track = client.publish(request).await.unwrap();
        assert!(track.publish_ok().is_some());
        for id in 0..5 {
            let payload = Bytes::from(format!("datagram {id}"));
            let header = ObjectHeader::new(0, id);
            track.datagram(header, payload, id == 4).unwrap();
        }
        track.publish_done(last).unwrap();
        // The session is gone now, but not before all of that has gone out.
    }));
    simulation.runtime.block_on(async {
        let Ok(Some(Request::Publish(request))) = server.next_request().await else {
            panic!("not the PUBLISH");
        };
        assert_eq!(request.full_track_name, full_track_name("mine"));
        let mut subscription = request.accept(PublishOk::default()).unwrap();
        assert!(subscription.subscribe_ok().is_none());
        for id in 0..5 {
            let item = subscription.next().await.unwrap().unwrap();
            let TrackItem::Datagram {
                header,
                payload,
                last_in_group,
                ..
            } = item
            else {
                panic!("{item:?}");
            };
            assert_eq!((header.group, header.id), (0, id));
            assert_eq!(payload, format!("datagram {id}"));
            assert_eq!(last_in_group, id == 4);
        }
        let end = subscription.next().await.unwrap();
        assert_eq!(end, Some(TrackItem::PublishDone(done)));
        assert_eq!(subscription.next().await.unwrap(), None);
        assert!(server.next_request().await.unwrap().is_none());
    });
    drop(server);
    simulation.finish();
}

// ---------------------------------------------------------------------------
// The handshake

/// EST-2: the server chooses. If the library lets us, by its own order.
#[rstest]
#[case(&[Draft18, Draft22], &[Draft22, Draft18], Draft22)]
#[case(&[Draft22, Draft18], &[Draft18, Draft22], Draft18)]
#[case(&[Draft18], &[Draft22, Draft18], Draft18)]
#[case(&[Draft22, Draft18], &[Draft22], Draft22)]
fn alpn_chooses_the_version(
    #[case] client: &[Version],
    #[case] server: &[Version],
    #[case] chosen: Version,
) {
    let mut options = Options::new(Draft22);
    options.client_versions = client.to_vec();
    options.server_versions = server.to_vec();
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    let first = options.client_versions.iter();
    let first = first.copied().find(|v| options.server_versions.contains(v));
    let chosen = if SERVER_CHOOSES_VERSION {
        chosen
    } else {
        first.unwrap()
    };
    assert_eq!((client.version(), server.version()), (chosen, chosen));
    drop((client, server));
    simulation.finish();
}

/// What the client hears of it. The server has nothing at the end.
fn assert_no_session(simulation: Simulation) -> Error {
    simulation.accept_all(|result| assert!(result.is_err(), "{result:?}"));
    let connect = timeout(&simulation.runtime, 60 * SECOND, simulation.connect());
    let result = simulation.runtime.block_on(connect);
    let error = result.expect("the client still waits").unwrap_err();
    simulation.finish();
    error
}

#[rstest]
fn no_common_version_is_no_session() {
    let mut options = Options::new(Draft18);
    options.server_versions = vec![Draft22];
    let error = assert_no_session(Simulation::new(&options));
    assert_eq!(reason(&error), Reason::NoCommonVersion);
}

#[rstest]
fn a_wrong_certificate_is_no_session(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.uri = "moqt://another.test:4433";
    let error = assert_no_session(Simulation::new(&options));
    assert_eq!(reason(&error), Reason::WrongCertificate);
}

/// EST-1.
#[rstest]
fn no_datagram_extension_is_no_session(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.server_transport = no_datagrams;
    let error = assert_no_session(Simulation::new(&options));
    let Error::Closed { code, by_peer, .. } = error else {
        panic!("{error:?}");
    };
    let violation = SessionCloseErrorCode::PROTOCOL_VIOLATION;
    assert_eq!((code, by_peer), (violation, false));
}

#[rstest]
fn a_server_that_is_not_there(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.up.lost_per_mille = 1000;
    options.client_transport = impatient;
    let error = assert_no_session(Simulation::new(&options));
    assert_eq!(reason(&error), Reason::TimedOut);
}

#[rstest]
fn a_full_server_refuses(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    simulation.server.set_max_connections(0);
    let error = assert_no_session(simulation);
    assert_eq!(reason(&error), Reason::Refused);
}

#[rstest]
fn a_closed_server_takes_nobody(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    simulation.server.close();
    let error = assert_no_session(simulation);
    // `quinn` does not answer any more.
    assert!(matches!(reason(&error), Reason::Refused | Reason::TimedOut));
}

// ---------------------------------------------------------------------------
// The end

/// Whether the client or the server closes: everybody who waits hears it on both sides,
/// and nothing is left of the connection.
#[rstest]
fn both_sides_learn_of_the_end(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] by_client: bool,
) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    let code = SessionCloseErrorCode::new(0x42);
    let ends = Arc::new(Mutex::new(Vec::new()));
    for (session, by_peer) in [(&client, !by_client), (&server, by_client)] {
        for wants_request in [true, false] {
            let (session, ends) = (session.clone(), ends.clone());
            simulation.runtime.spawn(Box::pin(async move {
                let error = if wants_request {
                    session.next_request().await.unwrap_err()
                } else {
                    session.next_event().await.unwrap_err()
                };
                let Error::Closed { code, by_peer: by } = error else {
                    panic!("{error:?}");
                };
                ends.lock().unwrap().push((code, by == by_peer));
            }));
        }
    }
    simulation.runtime.block_on(async {
        let session = if by_client { &client } else { &server };
        session.close_with(code, "enough").await;
        simulation.runtime.sleep(ms(200)).await;
        // It has ended, so this is no error.
        client.close().await;
        server.close().await;
        for session in [&client, &server] {
            let request = SubscribeRequest::new(full_track_name("video"));
            let error = session.subscribe(request).await.unwrap_err();
            assert!(matches!(error, Error::Closed { code: c, .. } if c == code));
        }
    });
    assert_eq!(*ends.lock().unwrap(), [(code, true); 4]);
    drop((client, server));
    simulation.finish();
}

/// The guide to deadlines says so. Nobody is there any more to hear of the end.
#[rstest]
fn closing_takes_a_second_at_most(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] is_cut: bool,
) {
    let simulation = Simulation::new(&Options::new(version));
    let (client, server) = simulation.sessions();
    if is_cut {
        simulation.up(|up| up.link.lost_per_mille = 1000);
        simulation.down(|down| down.link.lost_per_mille = 1000);
    }
    simulation.runtime.block_on(async {
        let begin = simulation.runtime.now();
        client.close().await;
        let time = simulation.runtime.now() - begin;
        assert!(time <= Duration::from_millis(1100), "{time:?}");
    });
    drop((client, server));
}

/// A limit around `connect`: it says goodbye and nothing more, and the next one can begin.
#[rstest]
fn a_connect_with_a_deadline(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.up.lost_per_mille = 1000;
    let simulation = Simulation::new(&options);
    let limit = Duration::from_secs(3);
    let connect = timeout(&simulation.runtime, limit, simulation.connect());
    let result = simulation.runtime.block_on(connect);
    assert!(result.is_none(), "{result:?}");
    let sent_after = |time| {
        let runtime = &simulation.runtime;
        runtime.block_on(runtime.sleep(time));
        simulation.up(|up| up.lost)
    };
    let sent = sent_after(SECOND);
    assert_eq!(sent_after(20 * SECOND), sent, "the connection goes on");
    simulation.up(|up| up.link.lost_per_mille = 0);
    let begin = simulation.runtime.now();
    drop(simulation.sessions());
    assert!(simulation.runtime.now() - begin < limit);
    simulation.finish();
}

/// The keep-alive holds the connection as long as the link works.
#[rstest]
fn a_connection_that_is_lost_ends_the_sessions(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    (options.client_transport, options.server_transport) = (impatient, impatient);
    let simulation = Simulation::new(&options);
    let (client, server) = simulation.sessions();
    let runtime = &simulation.runtime;
    let waiting = timeout(runtime, 20 * SECOND, client.next_event());
    let event = runtime.block_on(waiting);
    assert!(event.is_none(), "nothing happens on an idle connection");

    simulation.up(|up| up.link.lost_per_mille = 1000);
    simulation.down(|down| down.link.lost_per_mille = 1000);
    let since = runtime.now();
    for session in [&client, &server] {
        let error = runtime.block_on(session.next_event()).unwrap_err();
        assert_eq!(reason(&error), Reason::TimedOut);
    }
    assert!(runtime.now() - since < 7 * SECOND);
    drop((client, server));
    simulation.finish();
}

// ---------------------------------------------------------------------------
// Everything together

/// Whatever the links and the limits are: everything arrives, once and in order.
#[rstest]
fn random_links_lose_nothing(
    #[values(Draft18, Draft22)] version: Version,
    #[values(0, 1, 2, 3, 4, 5, 6, 7)] part: u64,
) {
    for seed in (part * 5..part * 5 + 5).step_by(STRIDE) {
        let mut rng = Rng(seed);
        let mut below = |limit| rng.next() % limit;
        let mut options = Options::new(version);
        options.seed = seed;
        for link in [&mut options.up, &mut options.down] {
            *link = Link {
                bits_per_second: 1_000_000 + below(20_000_000),
                delay: ms(below(150)),
                queue: 10_000 + usize::try_from(below(100_000)).unwrap(),
                lost_per_mille: below(80),
                ..Link::default()
            };
        }
        if below(3) == 0 {
            options.client_transport = few_streams;
        }
        options.server.settings.events.delivery = true;
        let tracks = ["a", "b", "c"].map(|name| {
            let (priority, kbps) = (u8::try_from(below(3)).unwrap(), 20 + below(1_500));
            let mut track = Track::new(name, priority, kbps, 1 + below(30));
            track.objects_per_group = 1 + below(20);
            track.begin = ms(below(500));
            track
        });
        let report = Show::run(&options, &tracks, 2 * SECOND);
        for track in &tracks {
            let arrivals = &report.arrivals[track.name];
            let mut objects: Vec<_> = arrivals.iter().map(|a| (a.group, a.object)).collect();
            objects.sort_unstable();
            objects.dedup();
            assert_eq!(objects.len(), arrivals.len(), "seed {seed}: one came twice");
            let made = report.made[track.name];
            assert_eq!(arrivals.len() as u64, made, "seed {seed}, {track:?}");
        }
        assert!(!report.delivered.is_empty(), "seed {seed}");
    }
}
