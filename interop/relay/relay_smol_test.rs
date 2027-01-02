//! That the relay also works on `smol`. Its other tests are on `tokio`.

#[allow(dead_code, unused_macros)]
#[path = "../../moqt/tests/common/sockets.rs"]
mod sockets;

use std::future::poll_fn;
use std::sync::Arc;
use std::time::Duration;

use moqr::RelaySettings;
use moqt::proto::Version;
use moqt::proto::code::PublishDoneStatusCode;
use moqt::proto::message::{PublishDone, PublishNamespace, SubscribeOk, SubscribeRequest};
use moqt::proto::object::TrackItem;
use moqt::proto::parameter::SubscribeParameters;
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::{Config, Error, MoQTSession, Request, Runtime, SmolRuntime, mode};
use moqx::relay::Relay;
use rstest::rstest;

use sockets::{Certificate, Kind};

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(SmolRuntime)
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
        let mut request = SubscribeRequest::new(track.clone()).with_params(
            SubscribeParameters::default().with_rendezvous_timeout(Duration::from_millis(50)),
        );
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
