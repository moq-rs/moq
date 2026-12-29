//! That sessions also work on `smol`, with real sockets and the real clock. The other
//! tests with real sockets are on `tokio`.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::{
    BeginSubgroupOptions, FullTrackName, ObjectHeader, PublishDone, PublishDoneStatusCode,
    SubgroupIdFormat, SubscribeOk, SubscribeRequest, TrackItem, TrackNamespace, Version,
};
use moqt::transport::quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use moqt::transport::quinn::{
    QuinnTransport, client_config, rustls, server_config, transport_config,
};
use moqt::{Config, Error, MoQSession, Request, Runtime, SmolRuntime, Transport, default_runtime};
use rstest::rstest;

const SIZE: usize = 3_000_000;

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(SmolRuntime)
}

/// A client and a server that know each other.
fn transports(version: Version) -> (QuinnTransport, QuinnTransport) {
    let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
    let certificate = made.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let local = "127.0.0.1:0".parse().unwrap();

    let tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key.into())
        .unwrap();
    let quic = server_config(tls, Version::ALL, transport_config()).unwrap();
    let server = QuinnTransport::server(runtime(), local, quic).unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).unwrap();
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let quic = client_config(tls, &[version], transport_config()).unwrap();
    let client = QuinnTransport::client(runtime(), local, quic).unwrap();
    (client, server)
}

/// Answers one subscription with one object.
async fn publish(server: QuinnTransport) -> Result<(), Error> {
    let connection = server.accept().await.unwrap();
    let session = MoQSession::accept(runtime(), connection, Config::default()).await?;
    let Some(Request::Subscribe(request)) = session.next_request().await? else {
        panic!("no subscription");
    };
    let mut track = request.accept(SubscribeOk::default())?;
    let options = BeginSubgroupOptions::default();
    let stream = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options);
    let mut stream = stream.await?;
    let mut header = ObjectHeader::new(0, 0);
    header.subgroup = Some(0);
    stream.object(header, Bytes::from(vec![7; SIZE])).await?;
    stream.end_of_subgroup()?;
    track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))?;
    // Until the client has it all, and closes.
    while session
        .next_event()
        .await
        .is_ok_and(|event| event.is_some())
    {}
    Ok(())
}

#[rstest]
#[timeout(Duration::from_secs(20))]
fn a_session_on_smol(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    // There is no `tokio` around this.
    let runtime = default_runtime().unwrap();
    assert_eq!(format!("{runtime:?}"), "SmolRuntime");
    let (client, server) = transports(version);
    let address = server.local_addr().unwrap();
    let uri = format!("moqt://{address}");
    smol::block_on(async {
        let publish = smol::spawn(publish(server));
        let config = Config::default();
        let session = MoQSession::connect(runtime, &client, address, &uri, config).await;
        let session = session.unwrap();
        assert_eq!(session.version(), version);
        let track = FullTrackName::new(TrackNamespace::new(["live"]), "one");
        let subscription = session.subscribe(SubscribeRequest::new(track)).await;
        let mut subscription = subscription.unwrap();
        let mut received = 0;
        while let Some(item) = subscription.next().await.unwrap() {
            if let TrackItem::ObjectPayload { payload, .. } = item {
                received += payload.len();
            }
        }
        assert_eq!(received, SIZE);
        session.close().await;
        publish.await.unwrap();
    });
}
