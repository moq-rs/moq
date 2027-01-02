//! What only WebTransport has, and what it does next to native QUIC. The other side is often a
//! `Peer`: it has nothing of our HTTP/3, only streams, and sends bytes that are written down here.

use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use moqt::mode::Endpoint;
use moqt::proto::Version;
use moqt::proto::code::{PublishDoneStatusCode, SessionCloseErrorCode};
use moqt::proto::message::SubscribeRequest;
use moqt::proto::object::TrackItem;
use moqt::proto::transport::StreamId;
use moqt::{Config, Error, MoQTSession, Runtime, Transport};
use rstest::rstest;

use Version::{Draft18, Draft22};

use crate::common::live::full_track_name;
use crate::common::runtime::{Slot, timeout};
use crate::kind::{only_native_server, use_native_client};
use crate::peer::Peer;
use crate::simulation::{NAME, Options, Reason, SERVER, Simulation, address, reason};

const SECOND: Duration = Duration::from_secs(1);

/// The code with which HTTP/3 ends without an error.
const NO_ERROR: u64 = 0x100;

/// A connection of the client of `simulation` for which nobody has done anything yet.
async fn plain(simulation: &Simulation) -> Peer {
    let connection = simulation.client.quic().open(address(SERVER), NAME);
    Peer::new(&simulation.runtime, connection.unwrap()).await
}

/// A client that has no HTTP/3 of ours.
struct Stranger {
    peer: Peer,
    /// The stream of the session.
    session: StreamId,
    /// What has come after the headers of the answer.
    rest: Vec<u8>,
}

/// Type, length and content. All of them are short in these tests.
fn frame(kind: &[u8], content: &[u8]) -> Vec<u8> {
    let length = u16::try_from(content.len()).unwrap() | 0x4000;
    [kind, &length.to_be_bytes(), content].concat()
}

/// A header of HTTP/3, without any compression.
fn header(name: &str, value: &str) -> Vec<u8> {
    let length = |flags: u8, most: u8, length: usize| match length.checked_sub(most.into()) {
        None => vec![flags | length as u8],
        Some(more) => vec![flags | most, u8::try_from(more).unwrap()], // Below 128.
    };
    let (of_name, of_value) = (length(0x20, 7, name.len()), length(0, 127, value.len()));
    [&of_name, name.as_bytes(), &of_value, value.as_bytes()].concat()
}

/// A number of QUIC with up to two bytes, and what follows it.
fn short(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (first, rest) = bytes.split_first()?;
    match first >> 6 {
        0 => Some(((*first).into(), rest)),
        1 => {
            let (second, rest) = rest.split_first()?;
            Some((usize::from(first & 0x3f) << 8 | usize::from(*second), rest))
        }
        _ => panic!("{first:x} begins a longer one"),
    }
}

/// Reads the next frame. Returns its type and its content, and leaves what comes after it.
async fn read(peer: &Peer, stream_id: StreamId, buffer: &mut Vec<u8>) -> (usize, Vec<u8>) {
    loop {
        let frame = short(buffer).and_then(|(kind, rest)| {
            let (length, rest) = short(rest)?;
            let (content, rest) = rest.split_at_checked(length)?;
            Some((kind, content.to_vec(), rest.to_vec()))
        });
        if let Some((kind, content, rest)) = frame {
            *buffer = rest;
            return (kind, content);
        }
        buffer.extend(peer.read(stream_id).await);
    }
}

/// What comes in front of the headers: they need no table.
const NO_TABLE: [u8; 2] = [0, 0];

/// The status 200 of the static table, and what we always say. Then the version.
fn accepted(version: &str) -> Vec<u8> {
    [
        &NO_TABLE[..],
        &[0xc0 | 25],
        &header("sec-webtransport-http3-draft", "draft02"),
        &header("wt-protocol", &format!("\"{version}\"")),
    ]
    .concat()
}

impl Stranger {
    async fn new(simulation: &Simulation, protocols: &str) -> (Self, Vec<u8>) {
        let peer = plain(simulation).await;
        let control = peer.open_uni();
        // SETTINGS_H3_DATAGRAM, and SETTINGS_WT_MAX_SESSIONS of draft 14.
        let settings = frame(&[4], &[0x33, 1, 0x94, 0xe9, 0xcd, 0x29, 1]);
        peer.write(control, &[0]);
        peer.write(control, &settings);
        let server = peer.accept_uni().await;
        let mut buffer = peer.read(server).await;
        assert_eq!(buffer.remove(0), 0);
        let (kind, settings) = read(&peer, server, &mut buffer).await;
        assert_eq!(kind, 4);
        // The server says the same, among others.
        for setting in [&[0x33, 1][..], &[0x94, 0xe9, 0xcd, 0x29, 1]] {
            assert!(settings.windows(setting.len()).any(|part| part == setting));
        }

        let request = [
            &NO_TABLE[..],
            &header(":method", "CONNECT"),
            &header(":scheme", "https"),
            &header(":authority", "relay.test:4433"),
            &header(":path", "/x?y"),
            &header(":protocol", "webtransport"),
            &header("wt-available-protocols", protocols),
        ];
        let session = peer.open_bidi();
        peer.write(session, &frame(&[1], &request.concat()));
        let mut rest = Vec::new();
        let (kind, response) = read(&peer, session, &mut rest).await;
        assert_eq!(kind, 1);
        let this = Self {
            peer,
            session,
            rest,
        };
        (this, response)
    }

    /// With a session.
    async fn connect(simulation: &Simulation) -> Self {
        let (this, response) = Self::new(simulation, "\"moqt-22\"").await;
        assert_eq!(response, accepted("moqt-22"));
        this
    }
}

/// EST-3: the server takes the first one of its own that the client offers.
#[test]
fn the_version_is_a_protocol_of_web_transport() {
    let simulation = Simulation::new(&Options::new(Draft22));
    simulation.accept_all(drop);
    for (protocols, chosen) in [
        ("\"moqt-18\", \"moqt-22\"", Version::ALL[0].alpn()),
        ("\"moqt-18\"", "moqt-18"),
        ("\"something\",\"moqt-22\";a=1", "moqt-22"),
    ] {
        let client = Stranger::new(&simulation, protocols);
        let (_client, response) = simulation.runtime.block_on(client);
        assert_eq!(response, accepted(chosen));
    }
    simulation.finish();
}

/// Without a version there is no session, and HTTP says so.
#[rstest]
#[case("")]
#[case("\"moqt-17\"")]
fn a_client_without_our_version(#[case] protocols: &str) {
    let simulation = Simulation::new(&Options::new(Draft22));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session.map(drop)));
    let client = Stranger::new(&simulation, protocols);
    let (client, response) = simulation.runtime.block_on(client);
    // The status 400 has the number 67 in the static table.
    let draft = header("sec-webtransport-http3-draft", "draft02");
    let expected = [&NO_TABLE[..], &[0xff, 67 - 63], &draft].concat();
    assert_eq!(response, expected);
    let result = simulation.runtime.block_on(accepted.get());
    assert!(matches!(result, Err(Error::Transport(_))), "{result:?}");
    drop(client);
    simulation.finish();
}

/// We open streams before we need them. The peer sees only those with something in them.
#[test]
fn no_stream_is_empty() {
    let simulation = Simulation::new(&Options::new(Draft22));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session.map(drop)));
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let client = Stranger::connect(&simulation).await;
        let control = client.peer.accept_uni().await;
        // The type, the session, and at least one byte of ours.
        let mut begin = client.peer.read(control).await;
        while begin.len() <= 3 {
            begin.extend(client.peer.read(control).await);
        }
        assert_eq!(begin[..3], [0x40, 0x54, 0]);
        let next = timeout(runtime, SECOND, client.peer.accept_uni()).await;
        assert!(next.is_none());
        let next = timeout(runtime, SECOND, client.peer.accept_bidi()).await;
        assert!(next.is_none());
    });
    simulation.finish();
}

/// It would have a place for ever.
#[test]
fn a_client_that_never_asks() {
    let simulation = Simulation::new(&Options::new(Draft22));
    let runtime = &simulation.runtime;
    let start = runtime.now();
    runtime.block_on(async {
        let accepted = Arc::new(Slot::default());
        let same = accepted.clone();
        simulation.accept_all(move |session| same.set(session.map(drop)));
        let connection = plain(&simulation).await;
        let result = accepted.get().await;
        assert!(matches!(result, Err(Error::Transport(_))), "{result:?}");
        connection.closed().await;
    });
    let took = runtime.now() - start;
    assert!((10 * SECOND..12 * SECOND).contains(&took), "{took:?}");
    simulation.finish();
}

/// One server, one port, and clients of both kinds. Nothing above the transport knows.
#[rstest]
fn native_quic_and_web_transport_side_by_side(#[values(Draft18, Draft22)] version: Version) {
    let simulation = Simulation::new(&Options::new(version));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session.unwrap()));
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let uri = "moqt://relay.test:4433/x";
        let (server, config) = (address(SERVER), Config::default());
        let mut sessions = Vec::new();
        let transports: [&dyn Transport; 2] = [&simulation.client, simulation.client.quic()];
        for (transport, is_native) in transports.into_iter().zip([false, true]) {
            if is_native {
                use_native_client(&simulation, version);
            }
            let runtime = simulation.dyn_runtime();
            let session =
                MoQTSession::<Endpoint>::connect(runtime, transport, server, uri, config.clone());
            let session = session.await.unwrap();
            assert_eq!(session.version(), version);
            let server = accepted.get().await;
            assert_eq!(server.peer_setup().path.as_deref(), Some("/x"));
            assert_eq!(
                server.peer_setup().authority.as_deref(),
                Some("relay.test:4433")
            );
            sessions.push((session, server));
        }
        for (client, _server) in sessions {
            client.close().await;
        }
    });
    simulation.finish();
}

/// The server has only native QUIC.
#[test]
fn a_server_without_web_transport() {
    let simulation = only_native_server();
    simulation.accept_all(drop);
    let error = simulation.runtime.block_on(simulation.connect()).err();
    assert_eq!(reason(&error.unwrap()), Reason::NoHttp);
    simulation.finish();
}

/// The close code has 32 bits, and arrives with its reason in a capsule. Then the server
/// waits a little, so that the client can read it.
#[test]
fn the_end_is_a_capsule() {
    let simulation = Simulation::new(&Options::new(Draft22));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session));
    simulation.runtime.block_on(async {
        let mut client = Stranger::connect(&simulation).await;
        // It breaks the rules: this is no SETUP.
        let control = client.peer.open_uni();
        let bytes = [&[0x40, 0x54, 0][..], &[0; 100]].concat();
        client.peer.write(control, &bytes);
        let (kind, capsule) = read(&client.peer, client.session, &mut client.rest).await;
        assert_eq!(kind, 0);
        // The type, a length, the code, and a reason.
        let (kind, rest) = short(&capsule).unwrap();
        let (length, end) = short(rest).unwrap();
        assert_eq!((kind, length), (0x2843, end.len()));
        assert_eq!(end[..4], [0, 0, 0, 3]);
        assert!(end.len() > 4 && end.is_ascii());
        assert!(accepted.get().await.is_err());
        assert_eq!(client.peer.closed().await, Some(NO_ERROR));
    });
    simulation.finish();
}

/// The same from the other side, also without a capsule.
#[rstest]
#[case(Some(7), 7)]
#[case(None, 0)]
fn the_client_ends_the_session(#[case] capsule: Option<u32>, #[case] told: u64) {
    let simulation = Simulation::new(&Options::new(Draft22));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session.map(drop)));
    simulation.runtime.block_on(async {
        let client = Stranger::connect(&simulation).await;
        if let Some(code) = capsule {
            let end = [&code.to_be_bytes()[..], b"enough"].concat();
            let bytes = frame(&[0], &frame(&[0x68, 0x43], &end));
            client.peer.write(client.session, &bytes);
        }
        client.peer.finish(client.session);
        let Err(Error::Closed { code, by_peer }) = accepted.get().await else {
            panic!("no end");
        };
        assert_eq!((code, by_peer), (SessionCloseErrorCode::new(told), true));
        client.peer.closed().await;
    });
    simulation.finish();
}

/// A peer that closes a session has to reset all its streams, and moxygen does that before it sends
/// the capsule. So the end of its control stream comes first, when the application has not read
/// everything yet. Nothing is lost, also if the capsule comes a little later.
#[rstest]
fn the_streams_end_before_the_session(#[values(0, 300)] capsule_after_ms: u64) {
    const GROUPS: u64 = 3;
    const OBJECTS: usize = 40;
    const SIZE: usize = 10_000; // The session takes 256 KiB, and then stops reading.
    let simulation = Simulation::new(&Options::new(Draft22));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session.unwrap()));
    let runtime = simulation.runtime.clone();
    let peer = async move {
        let client = Stranger::connect(&simulation).await;
        let Stranger { peer, session, .. } = &client;
        // Its SETUP is as good as any.
        let their_control = peer.accept_uni().await;
        let setup = peer.read(their_control).await;
        let control = peer.open_uni();
        peer.write(control, &setup);

        let request = peer.accept_bidi().await;
        peer.read(request).await;
        // SUBSCRIBE_OK: the alias, and no parameters.
        peer.write(request, &[4, 0, 2, 7, 0]);
        // PUBLISH_DONE: the track has ended, the number of streams, and no reason.
        peer.write(request, &[0xb, 0, 3, 2, GROUPS as u8, 0]);
        peer.finish(request);
        // Each comes right after the one before it.
        let length = (SIZE as u16 | 0x8000).to_be_bytes();
        let object = [&[0][..], &length, &[7; SIZE]].concat();
        for group in 0..GROUPS {
            let stream = peer.open_uni();
            // The type, the alias, the group, the subgroup and the priority.
            let header = [0x14, 7, group as u8, 0, 0x80];
            peer.write(stream, &[&[0x40, 0x54, 0][..], &header].concat());
            peer.write(stream, &object.repeat(OBJECTS));
            peer.finish(stream);
        }
        simulation.runtime.sleep(5 * SECOND).await; // It takes 1 second.

        peer.reset(control, NO_ERROR);
        peer.stop(their_control, NO_ERROR);
        let wait = Duration::from_millis(capsule_after_ms);
        simulation.runtime.sleep(wait).await;
        let capsule = frame(&[0x68, 0x43], &[0; 4]);
        peer.write(*session, &frame(&[0], &capsule));
        peer.finish(*session);
        peer.closed().await;
        drop(client);
        simulation
    };
    let finished = Arc::new(Slot::default());
    let same = finished.clone();
    runtime.spawn(Box::pin(async move { same.set(peer.await) }));
    let simulation = runtime.block_on(async {
        let session = accepted.get().await;
        let request = SubscribeRequest::new(full_track_name("video"));
        let mut subscription = session.subscribe(request).await.unwrap();
        runtime.sleep(8 * SECOND).await;
        let (mut received, mut ended, mut done) = (0, 0, None);
        while let Some(item) = subscription.next().await.unwrap() {
            match item {
                TrackItem::ObjectPayload { payload, .. } => received += payload.len(),
                TrackItem::EndOfSubgroup { .. } => ended += 1,
                TrackItem::PublishDone(publish_done) => done = Some(publish_done.status_code),
                TrackItem::Reset { .. } => panic!("{item:?} after {received} bytes"),
                _ => {}
            }
        }
        let all = GROUPS as usize * OBJECTS * SIZE;
        assert_eq!((received, ended), (all, GROUPS));
        assert_eq!(done, Some(PublishDoneStatusCode::TRACK_ENDED));
        let end = session.next_request().await;
        assert!(matches!(end, Ok(None)), "{end:?}");
        finished.get().await
    });
    simulation.finish();
}

/// QUIC ends with a code of HTTP/3, not with ours.
#[test]
fn a_connection_that_is_dropped() {
    let simulation = Simulation::new(&Options::new(Draft22));
    let server = simulation.server.clone();
    let runtime = simulation.runtime.clone();
    simulation.runtime.spawn(Box::pin(async move {
        let mut connection = server.accept().await.unwrap();
        let connected = poll_fn(|cx| connection.poll_connected(cx)).await.unwrap();
        assert_eq!(connected.version, Some(Draft22));
        // The answer has to leave.
        let forever = poll_fn(|cx| {
            while connection.poll_read(cx).is_ready() {}
            Poll::<()>::Pending
        });
        assert!(timeout(&runtime, SECOND, forever).await.is_none());
    }));
    simulation.runtime.block_on(async {
        let client = Stranger::connect(&simulation).await;
        assert_eq!(client.peer.closed().await, Some(NO_ERROR));
    });
    simulation.finish();
}

/// It says goodbye, and nothing is left of it a few round trips later, not only when a silent
/// connection would be lost.
#[test]
fn a_dropped_connection_is_soon_forgotten() {
    let simulation = Simulation::new(&Options::new(Draft22));
    simulation.accept_all(drop);
    let runtime = simulation.runtime.clone();
    let client = runtime.block_on(Stranger::connect(&simulation));
    let start = runtime.now();
    drop(client);
    simulation.finish();
    let took = runtime.now() - start;
    assert!(took < 5 * SECOND, "{took:?}");
}
