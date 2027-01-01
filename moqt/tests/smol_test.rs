//! That sessions also work on `smol`, with real sockets and the real clock. The other
//! tests with real sockets are on `tokio`.

#[allow(dead_code)]
#[path = "../../moqx/src/relay.rs"]
mod relay;
#[path = "common/sockets.rs"]
mod sockets;

use std::future::poll_fn;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqr::RelaySettings;
use moqt::proto::{
    BeginSubgroupOptions, FullTrackName, ObjectHeader, PublishDone, PublishDoneStatusCode,
    PublishNamespace, SubgroupIdFormat, SubscribeOk, SubscribeRequest, TrackItem, TrackNamespace,
    Version,
};
use moqt::{
    Config, Error, MoQTSession, Request, Runtime, SmolRuntime, Transport, default_runtime, mode,
};
use rstest::rstest;

use relay::Relay;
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

/// The publisher speaks the other draft. Nobody has published the track when the subscriber
/// comes, so the relay waits, which needs a timer.
#[rstest]
#[timeout(Duration::from_secs(20))]
fn a_relay_on_smol(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let certificate = Certificate::new();
    let server = certificate.server(Kind::Quinn, runtime());
    let address = server.local_addr().unwrap();
    let uri = format!("moqt://{address}");
    let relay = Relay::new(runtime(), RelaySettings::default());
    let connect = async |version| {
        let client = certificate.client(Kind::Quinn, runtime(), version);
        let config = Config::default();
        let session = MoQTSession::connect(runtime(), &*client, address, &uri, config).await;
        session.unwrap()
    };
    smol::block_on(async {
        smol::spawn(async move {
            while let Some(connection) = poll_fn(|cx| server.poll_accept(cx)).await {
                let relay = relay.clone();
                let session =
                    MoQTSession::<mode::Relay>::accept(runtime(), connection, Config::default());
                smol::spawn(async move { relay.run(session.await?).await }).detach();
            }
        })
        .detach();
        let subscriber = connect(version).await;
        let track = FullTrackName::new(TrackNamespace::new(["live"]), "one");
        let mut request = SubscribeRequest::new(track.clone());
        request.params.rendezvous_timeout = Some(Duration::from_millis(50));
        let result = subscriber.subscribe(request.clone()).await;
        assert!(matches!(result, Err(Error::Request(_))), "{result:?}");

        request.params.rendezvous_timeout = Some(Duration::from_secs(10));
        let publish = async {
            let other = [Version::Draft18, Version::Draft22];
            let other = other.into_iter().find(|other| *other != version).unwrap();
            let publisher = connect(other).await;
            let namespace = PublishNamespace::new(TrackNamespace::new(["live"]));
            let namespace = publisher.publish_namespace(namespace).await.unwrap();
            let Some(Request::Subscribe(request)) = publisher.next_request().await.unwrap() else {
                panic!("no subscription");
            };
            assert_eq!(request.full_track_name, track);
            let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
            let track = request.accept(SubscribeOk::default()).unwrap();
            track.publish_done(done).unwrap();
            (publisher, namespace)
        };
        let (subscription, _publisher) =
            smol::future::zip(subscriber.subscribe(request), publish).await;
        let done = subscription.unwrap().next().await.unwrap();
        assert!(matches!(done, Some(TrackItem::PublishDone(_))), "{done:?}");
    });
}

/// The task for the timeouts waits for a change of the relay, and its end is one.
#[test]
fn the_task_of_a_relay_ends_with_it() {
    let runtime = runtime();
    let relay = Relay::new(runtime.clone(), RelaySettings::default());
    smol::block_on(async {
        // The task waits by now.
        smol::Timer::after(Duration::from_millis(20)).await;
        assert!(Arc::strong_count(&runtime) > 1);
        drop(relay);
        for _ in 0..1000 {
            if Arc::strong_count(&runtime) == 1 {
                return;
            }
            smol::Timer::after(Duration::from_millis(5)).await;
        }
        panic!("the task goes on");
    });
}
