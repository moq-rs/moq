//! What only WebTransport has, and what it does next to native QUIC. The other side is often
//! one without our code: it speaks HTTP/3 with the streams of `quinn`, in bytes that are written
//! down here.

use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use moqt::proto::{SessionCloseErrorCode, Version};
use moqt::transport::quic::quinn::{
    QuinnTransport, client_config, quinn, server_config, transport_config,
};
use moqt::transport::web_transport::quinn as web;
use moqt::{Config, Error, MoQSession, Runtime, Transport};
use rstest::rstest;

use Version::{Draft18, Draft22};

use crate::common::runtime::{Slot, timeout};
use crate::simulation::{
    NAME, Options, Reason, SERVER, Simulation, address, client_tls, reason, server_tls,
};

const SECOND: Duration = Duration::from_secs(1);

/// A connection of the client of `simulation` for which nobody has done anything yet.
async fn plain(simulation: &Simulation) -> quinn::Connection {
    let quic = simulation.client.quic();
    let config = web::client_config(client_tls(), transport_config()).unwrap();
    let connecting = quic.quinn().connect_with(config, address(SERVER), NAME);
    connecting.unwrap().await.unwrap()
}

/// A client that has no code of ours.
struct Stranger {
    quinn: quinn::Connection,
    /// These have to stay open.
    _control: (quinn::SendStream, quinn::RecvStream),
    send: quinn::SendStream,
    receive: quinn::RecvStream,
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
async fn read(stream: &mut quinn::RecvStream, buffer: &mut Vec<u8>) -> (usize, Vec<u8>) {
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
        let chunk = stream.read_chunk(100, true).await.unwrap();
        buffer.extend_from_slice(&chunk.expect("more").bytes);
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
        let quinn = plain(simulation).await;
        let mut control = quinn.open_uni().await.unwrap();
        // SETTINGS_H3_DATAGRAM, and SETTINGS_WT_MAX_SESSIONS of draft 14.
        let settings = frame(&[4], &[0x33, 1, 0x94, 0xe9, 0xcd, 0x29, 1]);
        control.write_all(&[0]).await.unwrap();
        control.write_all(&settings).await.unwrap();
        let mut server = quinn.accept_uni().await.unwrap();
        let mut kind = [0xff];
        server.read_exact(&mut kind).await.unwrap();
        assert_eq!(kind, [0]);
        let (kind, settings) = read(&mut server, &mut Vec::new()).await;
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
        let (mut send, mut receive) = quinn.open_bi().await.unwrap();
        let request = frame(&[1], &request.concat());
        send.write_all(&request).await.unwrap();
        let mut rest = Vec::new();
        let (kind, response) = read(&mut receive, &mut rest).await;
        assert_eq!(kind, 1);
        let this = Self {
            quinn,
            _control: (control, server),
            send,
            receive,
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
        let mut control = client.quinn.accept_uni().await.unwrap();
        let begin = control.read_chunk(100, true).await.unwrap().unwrap();
        // The type, the session, and at least one byte of ours.
        assert_eq!(begin.bytes[..3], [0x40, 0x54, 0]);
        assert!(begin.bytes.len() > 3);
        let next = timeout(runtime, SECOND, client.quinn.accept_uni()).await;
        assert!(next.is_none());
        let next = timeout(runtime, SECOND, client.quinn.accept_bi()).await;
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
    let endpoint = simulation.client.quic().quinn().clone();
    let native = QuinnTransport::new(simulation.dyn_runtime(), endpoint);
    let config = client_config(client_tls(), &[version], transport_config());
    native.set_client_config(config.unwrap());
    let runtime = &simulation.runtime;
    runtime.block_on(async {
        let uri = "moqt://relay.test:4433/x";
        let (server, config) = (address(SERVER), Config::default());
        let mut sessions = Vec::new();
        let transports: [&dyn Transport; 2] = [&native, &simulation.client];
        for transport in transports {
            let runtime = simulation.dyn_runtime();
            let session = MoQSession::connect(runtime, transport, server, uri, config.clone());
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
    drop(native);
    simulation.finish();
}

/// The server has only native QUIC.
#[test]
fn a_server_without_web_transport() {
    let simulation = Simulation::new(&Options::new(Draft22));
    let config = server_config(server_tls(), Version::ALL, transport_config());
    let endpoint = simulation.server.quic().quinn();
    endpoint.set_server_config(Some(config.unwrap()));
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
        let mut control = client.quinn.open_uni().await.unwrap();
        let bytes = [&[0x40, 0x54, 0][..], &[0; 100]].concat();
        control.write_all(&bytes).await.unwrap();
        let (kind, capsule) = read(&mut client.receive, &mut client.rest).await;
        assert_eq!(kind, 0);
        // The type, a length, the code, and a reason.
        let (kind, rest) = short(&capsule).unwrap();
        let (length, end) = short(rest).unwrap();
        assert_eq!((kind, length), (0x2843, end.len()));
        assert_eq!(end[..4], [0, 0, 0, 3]);
        assert!(end.len() > 4 && end.is_ascii());
        assert!(accepted.get().await.is_err());
        let quinn::ConnectionError::ApplicationClosed(close) = client.quinn.closed().await else {
            panic!("not closed by HTTP/3");
        };
        assert_eq!(close.error_code.into_inner(), 0x100);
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
        let mut client = Stranger::connect(&simulation).await;
        if let Some(code) = capsule {
            let end = [&code.to_be_bytes()[..], b"enough"].concat();
            let bytes = frame(&[0], &frame(&[0x68, 0x43], &end));
            client.send.write_all(&bytes).await.unwrap();
        }
        client.send.finish().unwrap();
        let Err(Error::Closed { code, by_peer }) = accepted.get().await else {
            panic!("no end");
        };
        assert_eq!((code, by_peer), (SessionCloseErrorCode::new(told), true));
        client.quinn.closed().await;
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
        let quinn::ConnectionError::ApplicationClosed(close) = client.quinn.closed().await else {
            panic!("not closed by HTTP/3");
        };
        assert_eq!(close.error_code.into_inner(), 0x100);
    });
    simulation.finish();
}
