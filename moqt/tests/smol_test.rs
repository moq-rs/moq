//! That sessions also work on `smol`, with real sockets and the real clock. The other
//! tests with real sockets are on `tokio`.

#[path = "common/sockets.rs"]
mod sockets;

use std::future::poll_fn;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::Version;
use moqt::proto::code::PublishDoneStatusCode;
use moqt::proto::message::{PublishDone, SubscribeOk, SubscribeRequest};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::{Config, Error, MoQTSession, Request, Runtime, SmolRuntime, Transport, default_runtime};
use rstest::rstest;

use sockets::{Certificate, Kind};

const SIZE: usize = 3_000_000;

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(SmolRuntime)
}

/// Answers one subscription with one object.
async fn publish(server: Arc<dyn Transport>) -> Result<(), Error> {
    let connection = poll_fn(|cx| server.poll_accept(cx)).await.unwrap();
    let session = MoQTSession::accept(runtime(), connection, Config::default()).await?;
    let Some(Request::Subscribe(request)) = session.next_request().await? else {
        panic!("no subscription");
    };
    let mut track = request.accept(SubscribeOk::default())?;
    let options = BeginSubgroupOptions::default();
    let stream = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options);
    let mut stream = stream.await?;
    let header = ObjectHeader::new(0, 0).with_subgroup(0);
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

#[cfg(feature = "web-transport-quiche")]
#[rstest]
#[timeout(Duration::from_secs(20))]
fn a_session_on_smol_and_web_transport_and_quiche(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    session(Kind::QuicheWeb, version);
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
        let session = MoQTSession::connect(runtime, &*client, address, &uri, config).await;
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
