//! That sessions work over a real transport, from the handshake to the end.

use std::time::Duration;

use bytes::Bytes;
use moqt::proto::{
    BeginSubgroupOptions, Command, ControlMessage, DataStreamId, Event, FlowControlState,
    ObjectHeader, PublishDone, PublishDoneStatusCode, PublishOk, PublishRequest, RequestId,
    ResetStreamErrorCode, SessionCloseErrorCode, SubgroupIdFormat, SubscribeOk, SubscribeRequest,
    TrackData, TrackItem, Version,
};
use moqt::transport::quinn::quinn_proto::{ConnectionError, TransportConfig, VarInt};
use moqt::transport::quinn::transport_config;
use moqt::{Connection, SessionId};
use rstest::rstest;
use sansio::Protocol;

use Version::{Draft18, Draft22};

use crate::live::{Show, Track, full_track_name};
use crate::network::{Link, Rng};
use crate::simulation::{Options, Output, Simulation};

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
    assert!(report.latency("video", 99) < ms(60));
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

fn few_streams() -> TransportConfig {
    let mut config = transport_config();
    // One is the control stream.
    config.max_concurrent_uni_streams(3_u8.into());
    config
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
    assert!(report.latency("video", 50) < ms(100));
}

#[rstest]
fn the_publisher_learns_what_has_arrived(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.server.events.delivery = true;
    let track = Track::new("video", 128, 2_000, 25);
    let report = Show::run(&options, &[track], 5 * SECOND);
    let mut streams: Vec<_> = report.delivered.iter().map(|(_, id, _)| id.0).collect();
    streams.sort_unstable();
    assert_eq!(streams, [0, 1, 2, 3, 4]); // One for each group, each once.
    for (_, _, latency) in &report.delivered {
        // There and back.
        assert!((ms(40)..ms(120)).contains(latency), "{latency:?}");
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
    let mut show = Show::begin(&options, &tracks, 6 * SECOND);
    show.play_until(ms(500));
    let flow_control = |show: &mut Show, state| {
        let request_id = RequestId::Local(0);
        let command = Command::FlowControl { request_id, state };
        show.simulation.client_command(command).unwrap();
    };
    flow_control(&mut show, FlowControlState::Blocked);
    let before = show.report.arrivals["paused"].len();
    show.play_until(5 * SECOND);
    assert_eq!(show.report.arrivals["paused"].len(), before);
    assert!(show.report.arrivals["other"].len() > 120);
    let sent = show.simulation.down.delivered_bytes;
    // The objects made so far have 3.75 MB. The window of a stream is 1 MiB.
    assert!(sent < 2_500_000, "{sent}");

    flow_control(&mut show, FlowControlState::Unblocked);
    show.play();
    let report = show.finish();
    assert_eq!(report.arrivals["paused"].len(), 150);
    assert_eq!(report.arrivals["other"].len(), 150);
    assert!(report.latency("other", 80) < ms(60));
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
    let mut show = Show::begin(&options, &[paused, other], 9 * SECOND);
    let command = Command::FlowControl {
        request_id: RequestId::Local(0),
        state: FlowControlState::Blocked,
    };
    show.simulation.client_command(command).unwrap();
    show.play_until(10 * SECOND);
    assert!(!show.report.arrivals.contains_key("paused"));
    assert_eq!(show.report.arrivals["other"].len(), 100);
}

/// The publisher has to wait for the application, and goes on as soon as that reads.
#[rstest]
fn an_application_that_reads_late(#[values(Draft18, Draft22)] version: Version) {
    let options = Options::new(version);
    let mut track = Track::new("video", 128, 4_000, 25);
    track.objects_per_group = 1000;
    let mut show = Show::begin(&options, &[track], 5 * SECOND);
    show.simulation.client_reads = false;
    show.play_until(8 * SECOND);
    assert!(show.simulation.down.delivered_bytes < 1_600_000); // Of 2.5 MB.
    show.simulation.client_reads = true;
    show.play();
    // 1.5 MB at 10 Mbit/s, and nobody waited for a timer.
    let report = show.finish();
    assert_eq!(report.arrivals["video"].len(), 125);
    let last = report.arrivals["video"].last().unwrap();
    assert!(last.made_at + last.latency < 10 * SECOND, "{last:?}");
}

/// The queue says that it gets full, before it has to drop anything.
#[rstest]
fn a_marked_packet_slows_the_sender_down(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.down.bits_per_second = 3_000_000;
    options.down.marks = true;
    let track = Track::new("video", 128, 20_000, 25);
    let mut show = Show::begin(&options, &[track], 5 * SECOND);
    show.play_until(5 * SECOND);
    let connection = show.simulation.server.connection(SessionId::new(0));
    let path = connection.unwrap().quinn().stats().path;
    assert!(show.simulation.down.marked > 0);
    assert!(path.congestion_events > 0);
    assert_eq!((path.lost_packets, show.simulation.down.lost), (0, 0));
}

/// The subscriber has enough of it in the middle of a large object.
#[rstest]
fn a_cancelled_subscription_sends_no_more_data(#[values(Draft18, Draft22)] version: Version) {
    const SIZE: usize = 500_000; // It would take 400 ms.
    let mut simulation = Simulation::new(&Options::new(version));
    let session_id = simulation.connect();
    let id = RequestId::Local(0);
    let subscribe = SubscribeRequest::new(full_track_name("video"));
    let control = |request_id, message| Command::Control {
        request_id,
        message,
    };
    let command = control(id, ControlMessage::Subscribe(subscribe));
    simulation.client_command(command).unwrap();

    let code = ResetStreamErrorCode::CANCELLED;
    let (mut is_cancelled, mut has_ended) = (false, false);
    while let Some(output) = simulation.next(simulation.start + 10 * SECOND) {
        match output {
            Output::Server(_, Event::Control { request_id, .. }) => {
                let ok = ControlMessage::SubscribeOk(SubscribeOk::default());
                let command = control(request_id, ok);
                simulation.server_command(session_id, command).unwrap();
                let data_stream_id = DataStreamId::new(0);
                let mut header = ObjectHeader::new(0, 0);
                header.subgroup = Some(0);
                for item in [
                    TrackItem::BeginSubgroup {
                        data_stream_id,
                        group: 0,
                        subgroup: SubgroupIdFormat::Zero,
                        priority: None,
                        options: BeginSubgroupOptions::default(),
                    },
                    TrackItem::BeginObject {
                        data_stream_id,
                        header,
                        length: SIZE as u64,
                        at: simulation.now,
                    },
                    TrackItem::ObjectPayload {
                        data_stream_id,
                        payload: Bytes::from(vec![7; SIZE]),
                    },
                ] {
                    let data = TrackData::new(request_id, item);
                    simulation.server_write(session_id, data).unwrap();
                }
            }
            Output::Server(_, Event::Cancel { code: reason, .. }) => {
                assert_eq!(reason, Some(code));
                has_ended = true;
            }
            Output::ClientData(data) => {
                assert!(!is_cancelled, "{data:?}");
                if matches!(data.item, TrackItem::ObjectPayload { .. }) {
                    is_cancelled = true;
                    let command = Command::Cancel {
                        request_id: id,
                        code: Some(code),
                    };
                    simulation.client_command(command).unwrap();
                }
            }
            _ => {}
        }
    }
    assert!(has_ended);
    let bytes = simulation.down.delivered_bytes;
    assert!(bytes < SIZE as u64 / 2, "{bytes}");
}

/// A track in the other direction, with datagrams.
#[rstest]
fn a_client_publishes(#[values(Draft18, Draft22)] version: Version) {
    let mut simulation = Simulation::new(&Options::new(version));
    let session_id = simulation.connect();
    let publish = PublishRequest::new(full_track_name("mine"));
    let command = Command::Control {
        request_id: RequestId::Local(0),
        message: ControlMessage::Publish(publish),
    };
    simulation.client_command(command).unwrap();
    let asked = simulation.next(simulation.start + SECOND);
    let Some(Output::Server(_, Event::Control { request_id, .. })) = asked else {
        panic!("{asked:?}");
    };
    let command = Command::Control {
        request_id,
        message: ControlMessage::PublishOk(PublishOk::default()),
    };
    simulation.server_command(session_id, command).unwrap();
    let accepted = simulation.next(simulation.start + SECOND);
    assert!(matches!(
        accepted,
        Some(Output::Client(Event::Control { .. }))
    ));

    let at = simulation.now;
    let datagram = |id| TrackItem::Datagram {
        header: ObjectHeader::new(0, id),
        payload: Bytes::from(format!("datagram {id}")),
        last_in_group: false,
        at,
    };
    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
    let mut sent: Vec<_> = (0..5).map(datagram).collect();
    sent.push(TrackItem::PublishDone(done));
    for item in &sent {
        let data = TrackData::new(RequestId::Local(0), item.clone());
        simulation.client_write(data).unwrap();
    }
    let mut received = Vec::new();
    while let Some(output) = simulation.next(simulation.start + 5 * SECOND) {
        match output {
            Output::ServerData(id, data) => {
                assert_eq!((id, data.request_id), (session_id, request_id));
                received.push(data.item);
            }
            other => panic!("{other:?}"),
        }
    }
    // Only the time of arrival is another one.
    for item in sent.iter_mut().chain(&mut received) {
        if let TrackItem::Datagram { at: time, .. } = item {
            *time = at;
        }
    }
    assert_eq!(received, sent);
}

// ---------------------------------------------------------------------------
// The handshake

/// EST-2: the server chooses, by its own order.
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
    let mut simulation = Simulation::new(&options);
    let session_id = simulation.connect();
    assert_eq!(simulation.client.connection().version(), Some(chosen));
    let connection = simulation.server.connection(session_id).unwrap();
    assert_eq!(connection.version(), Some(chosen));
}

/// Only the client hears of it. What the server knows is gone at the end.
fn assert_no_session(options: &Options) -> Simulation {
    let mut simulation = Simulation::new(options);
    let until = simulation.start + 60 * SECOND;
    let mut outputs = Vec::new();
    while let Some(output) = simulation.next(until) {
        outputs.push(output);
    }
    assert!(
        matches!(outputs[..], [Output::Client(Event::Closed { .. })]),
        "{outputs:?}"
    );
    assert!(simulation.client.is_closed() && simulation.client.session().is_none());
    assert!(simulation.server.is_idle());
    simulation
}

#[rstest]
fn no_common_version_is_no_session() {
    let mut options = Options::new(Draft18);
    options.server_versions = vec![Draft22];
    let simulation = assert_no_session(&options);
    let error = simulation.client.connection().error();
    assert!(matches!(error, Some(ConnectionError::ConnectionClosed(_))));
}

#[rstest]
fn a_wrong_certificate_is_no_session(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.server_name = "another.test";
    let simulation = assert_no_session(&options);
    let error = simulation.client.connection().error();
    assert!(matches!(error, Some(ConnectionError::TransportError(_))));
}

fn no_datagrams() -> TransportConfig {
    let mut config = transport_config();
    config.datagram_receive_buffer_size(None);
    config
}

/// EST-1.
#[rstest]
fn no_datagram_extension_is_no_session(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.server_transport = no_datagrams;
    let mut simulation = Simulation::new(&options);
    let until = simulation.start + 60 * SECOND;
    let mut closed = None;
    while let Some(output) = simulation.next(until) {
        if let Output::Client(event) = output {
            assert_eq!(closed.replace(event), None);
        }
    }
    let event = Event::Closed {
        code: SessionCloseErrorCode::PROTOCOL_VIOLATION,
        by_peer: false,
    };
    assert_eq!(closed, Some(event));
    assert!(simulation.server.is_idle());
}

#[rstest]
fn a_server_that_is_not_there(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.up.lost_per_mille = 1000;
    let simulation = assert_no_session(&options);
    let error = simulation.client.connection().error();
    assert_eq!(error, Some(&ConnectionError::TimedOut));
}

#[rstest]
fn a_full_server_refuses(#[values(Draft18, Draft22)] version: Version) {
    let options = Options::new(version);
    let mut simulation = Simulation::new(&options);
    simulation.server.set_max_connections(0);
    let event = simulation.next(simulation.start + SECOND);
    assert!(matches!(event, Some(Output::Client(Event::Closed { .. }))));
    assert!(simulation.server.is_idle());
}

#[rstest]
fn a_closed_server_takes_nobody(#[values(Draft18, Draft22)] version: Version) {
    let mut simulation = Simulation::new(&Options::new(version));
    simulation.server.close(simulation.now).unwrap();
    let event = simulation.next(simulation.start + 60 * SECOND);
    assert!(matches!(event, Some(Output::Client(Event::Closed { .. }))));
    assert!(simulation.server.is_idle());
}

// ---------------------------------------------------------------------------
// The end

/// Whether the client or the server closes: each side hears it once, and the server
/// forgets the connection.
#[rstest]
fn both_sides_learn_of_the_end(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] by_client: bool,
) {
    let mut simulation = Simulation::new(&Options::new(version));
    let session_id = simulation.connect();
    let code = SessionCloseErrorCode::new(0x42);
    let close = Command::Close {
        code,
        reason: "enough".to_owned(),
    };
    if by_client {
        simulation.client_command(close).unwrap();
    } else {
        simulation.server_command(session_id, close).unwrap();
    }
    let (mut client, mut server) = (Vec::new(), Vec::new());
    while let Some(output) = simulation.next(simulation.start + 10 * SECOND) {
        match output {
            Output::Client(event) => client.push(event),
            Output::Server(id, event) => {
                assert_eq!(id, session_id);
                server.push(event);
            }
            other => panic!("{other:?}"),
        }
    }
    let closed = |by_peer| [Event::Closed { code, by_peer }];
    assert_eq!(client, closed(!by_client));
    assert_eq!(server, closed(by_client));
    assert!(simulation.client.is_closed() && simulation.server.is_idle());
}

fn impatient() -> TransportConfig {
    let mut config = transport_config();
    config
        .keep_alive_interval(Some(SECOND))
        .max_idle_timeout(Some(VarInt::from_u32(5_000).into()));
    config
}

/// With a subscription that is open. The keep-alive holds the connection as long as
/// the link works.
#[rstest]
fn a_connection_that_is_lost_ends_the_sessions(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    (options.client_transport, options.server_transport) = (impatient, impatient);
    let mut simulation = Simulation::new(&options);
    let session_id = simulation.connect();
    let output = simulation.next(simulation.start + 20 * SECOND);
    assert_eq!(output, None, "nothing happens on an idle connection");

    simulation.up.link.lost_per_mille = 1000;
    simulation.down.link.lost_per_mille = 1000;
    let since = simulation.now;
    let closed = Event::Closed {
        code: SessionCloseErrorCode::INTERNAL_ERROR,
        by_peer: false,
    };
    let mut outputs = Vec::new();
    while let Some(output) = simulation.next(since + 20 * SECOND) {
        assert!(simulation.now - since < 7 * SECOND);
        outputs.push(output);
    }
    assert_eq!(outputs.len(), 2);
    assert!(outputs.contains(&Output::Client(closed.clone())));
    assert!(outputs.contains(&Output::Server(session_id, closed)));
    assert!(simulation.server.is_idle());
    let error = simulation.client.connection().error();
    assert_eq!(error, Some(&ConnectionError::TimedOut));
}

// ---------------------------------------------------------------------------
// Everything together

/// Whatever the links and the limits are: everything arrives, once and in order.
#[rstest]
fn random_links_lose_nothing(
    #[values(Draft18, Draft22)] version: Version,
    #[values(0, 1, 2, 3, 4, 5, 6, 7)] part: u64,
) {
    for seed in part * 5..part * 5 + 5 {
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
        options.server.events.delivery = true;
        // A stream that is late must not be given up.
        options.client.publish_done_stream_count_timeout = 30 * SECOND;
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
