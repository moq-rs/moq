//! What only WebTransport has, and what it does next to native QUIC. The other side is often
//! one without our code: it speaks HTTP/3 with the streams of `quinn`.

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
use web_transport_proto::{Capsule, ConnectRequest, ConnectResponse, Frame, Settings, VarInt};

use Version::{Draft18, Draft22};

use crate::runtime::{Slot, timeout};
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
    /// What has come after the answer.
    rest: Vec<u8>,
}

/// Reads until there is enough, and leaves what comes after it.
async fn read<T, E>(
    stream: &mut quinn::RecvStream,
    buffer: &mut Vec<u8>,
    decode: impl Fn(&mut &[u8]) -> Result<T, E>,
) -> T {
    loop {
        let mut bytes = &buffer[..];
        if let Ok(result) = decode(&mut bytes) {
            *buffer = bytes.to_vec();
            return result;
        }
        let chunk = stream.read_chunk(100, true).await.unwrap();
        buffer.extend_from_slice(&chunk.expect("more").bytes);
    }
}

impl Stranger {
    async fn new(simulation: &Simulation, protocols: &[&str]) -> (Self, ConnectResponse) {
        let quinn = plain(simulation).await;
        let mut control = quinn.open_uni().await.unwrap();
        let mut settings = Settings::default();
        settings.enable_webtransport(1);
        let mut bytes = Vec::new();
        settings.encode(&mut bytes);
        control.write_all(&bytes).await.unwrap();
        let mut server = quinn.accept_uni().await.unwrap();
        let mut rest = Vec::new();
        let settings = read(&mut server, &mut rest, |bytes| Settings::decode(bytes));
        assert_eq!(settings.await.supports_webtransport(), 1);

        let url = url::Url::parse("https://relay.test:4433/x?y").unwrap();
        let protocols = protocols.iter().map(ToString::to_string);
        let mut bytes = Vec::new();
        let request = ConnectRequest::new(url).with_protocols(protocols);
        request.encode(&mut bytes).unwrap();
        let (mut send, mut receive) = quinn.open_bi().await.unwrap();
        send.write_all(&bytes).await.unwrap();
        let mut rest = Vec::new();
        let response = read(&mut receive, &mut rest, |bytes| {
            ConnectResponse::decode(bytes)
        });
        let response = response.await;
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
        let (this, response) = Self::new(simulation, &["moqt-22"]).await;
        assert_eq!(response.status, 200);
        this
    }
}

/// EST-3: the server takes the first one of its own that the client offers.
#[test]
fn the_version_is_a_protocol_of_web_transport() {
    let simulation = Simulation::new(&Options::new(Draft22));
    simulation.accept_all(drop);
    for (protocols, chosen) in [
        (&["moqt-18", "moqt-22"][..], Version::ALL[0].alpn()),
        (&["moqt-18"], "moqt-18"),
        (&["something", "moqt-22"], "moqt-22"),
    ] {
        let client = Stranger::new(&simulation, protocols);
        let (_client, response) = simulation.runtime.block_on(client);
        assert_eq!(response.status, 200);
        assert_eq!(response.protocol.as_deref(), Some(chosen));
    }
    simulation.finish();
}

/// Without a version there is no session, and HTTP says so.
#[rstest]
#[case(&[])]
#[case(&["moqt-17"])]
fn a_client_without_our_version(#[case] protocols: &[&str]) {
    let simulation = Simulation::new(&Options::new(Draft22));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session.map(drop)));
    let client = Stranger::new(&simulation, protocols);
    let (client, response) = simulation.runtime.block_on(client);
    assert_eq!((response.status.as_u16(), response.protocol), (400, None));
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
        let end = read(&mut client.receive, &mut client.rest, |bytes| {
            assert!(
                bytes
                    .first()
                    .is_none_or(|kind| Frame(VarInt::from_u32((*kind).into())) == Frame::DATA)
            );
            let mut frame = bytes.get(2..).unwrap_or_default();
            Capsule::decode(&mut frame)
        });
        let end = end.await;
        assert!(
            matches!(end, Capsule::CloseWebTransportSession { code: 3, .. }),
            "{end:?}"
        );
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
            let reason = "enough".to_owned();
            let mut bytes = Vec::new();
            Capsule::CloseWebTransportSession { code, reason }.encode(&mut bytes);
            let length = u8::try_from(bytes.len()).unwrap();
            client.send.write_all(&[0, length]).await.unwrap();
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
