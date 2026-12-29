//! What only WebTransport has, and what it does next to native QUIC.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::Version;
use moqt::transport::quic::quinn::{
    QuinnTransport, client_config, quinn, server_config, transport_config,
};
use moqt::transport::web_transport::quinn as web;
use moqt::{Config, Error, MoQSession, Runtime, Transport};
use rstest::rstest;
use web::web_transport_quinn::{Session, proto::ConnectRequest};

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

/// As a client of another library sees our server.
async fn stranger(simulation: &Simulation, protocols: &[&str]) -> Result<Session, String> {
    let url: ConnectRequest = "https://relay.test:4433/x?y"
        .parse::<url::Url>()
        .unwrap()
        .into();
    let request = url.with_protocols(protocols.iter().map(ToString::to_string));
    let session = Session::connect(plain(simulation).await, request).await;
    session.map_err(|error| format!("{error:?}"))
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
        let session = simulation
            .runtime
            .block_on(stranger(&simulation, protocols));
        assert_eq!(session.unwrap().protocol(), Some(chosen));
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
    let session = simulation
        .runtime
        .block_on(stranger(&simulation, protocols));
    let error = session.err().unwrap();
    assert!(error.contains("400"), "{error}");
    let result = simulation.runtime.block_on(accepted.get());
    assert!(matches!(result, Err(Error::Transport(_))), "{result:?}");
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
        let session = stranger(&simulation, &["moqt-22"]).await.unwrap();
        let mut control = session.accept_uni().await.unwrap();
        let begin = control.read_chunk(100, true).await.unwrap();
        assert!(!begin.unwrap().bytes.is_empty());
        let next = timeout(runtime, SECOND, session.accept_uni()).await;
        assert!(next.is_none());
        let next = timeout(runtime, SECOND, session.accept_bi()).await;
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

/// The close code has 32 bits, and arrives with its reason in a capsule.
#[test]
fn the_end_is_a_capsule() {
    let simulation = Simulation::new(&Options::new(Draft22));
    let accepted = Arc::new(Slot::default());
    let same = accepted.clone();
    simulation.accept_all(move |session| same.set(session));
    simulation.runtime.block_on(async {
        let session = stranger(&simulation, &["moqt-22"]).await.unwrap();
        // It breaks the rules: this is no SETUP.
        let mut control = session.open_uni().await.unwrap();
        control
            .write_chunk(Bytes::from_static(&[0; 100]))
            .await
            .unwrap();
        let error = format!("{:?}", session.closed().await);
        assert!(error.contains("Closed(3, "), "{error}");
        assert!(accepted.get().await.is_err());
    });
    simulation.finish();
}
