//! That sessions also work on `smol`, with real sockets and the real clock. The other
//! tests with real sockets are on `tokio`.

mod transports;

use std::future::poll_fn;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::{
    BeginSubgroupOptions, FullTrackName, ObjectHeader, PublishDone, PublishDoneStatusCode,
    SubgroupIdFormat, SubscribeOk, SubscribeRequest, TrackItem, TrackNamespace, Version,
};
use moqt::{Config, Error, MoQSession, Request, Runtime, SmolRuntime, Transport, default_runtime};
use rstest::rstest;

use transports::{Certificate, Kind};

const SIZE: usize = 3_000_000;

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(SmolRuntime)
}

/// Answers one subscription with one object.
async fn publish(server: Arc<dyn Transport>) -> Result<(), Error> {
    let connection = poll_fn(|cx| server.poll_accept(cx)).await.unwrap();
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
    session(Kind::Quinn, version);
}

#[cfg(feature = "transport-quiche")]
#[rstest]
#[timeout(Duration::from_secs(20))]
fn a_session_on_smol_and_quiche(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    session(Kind::Quiche, version);
}

#[cfg(feature = "web-transport-quinn")]
#[rstest]
#[timeout(Duration::from_secs(20))]
fn a_session_on_smol_and_web_transport(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    session(Kind::QuinnWeb, version);
}

/// Its library panics without `tokio`. We say it with an error.
#[cfg(feature = "web-transport-quiche")]
#[test]
fn web_transport_on_quiche_needs_tokio() {
    let client = Certificate::new().client(Kind::QuicheWeb, runtime(), Version::Draft22);
    let address = "127.0.0.1:4433".parse().unwrap();
    let uri = format!("moqt://{address}");
    let session = MoQSession::connect(runtime(), &*client, address, &uri, Config::default());
    let session = smol::block_on(session);
    assert!(matches!(session, Err(Error::Transport(_))), "{session:?}");
}

fn session(kind: Kind, version: Version) {
    // There is no `tokio` around this.
    let runtime = default_runtime().unwrap();
    assert_eq!(format!("{runtime:?}"), "SmolRuntime");
    let certificate = Certificate::new();
    let server = certificate.server(kind, self::runtime());
    let client = certificate.client(kind, self::runtime(), version);
    let address = server.local_addr().unwrap();
    let uri = format!("moqt://{address}");
    smol::block_on(async {
        let publish = smol::spawn(publish(server));
        let config = Config::default();
        let session = MoQSession::connect(runtime, &*client, address, &uri, config).await;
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
