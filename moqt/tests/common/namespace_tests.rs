//! PUBLISH_NAMESPACE, SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS, and what comes on their streams.

use std::time::Duration;

use bytes::Bytes;
use moqt::proto::Version;
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use moqt::proto::message::{
    Goaway, PublishDone, PublishNamespace, PublishNamespaceOk, PublishOk, PublishRequest,
    RequestError, RequestUpdateOk, SubscribeNamespace, SubscribeNamespaceOk, SubscribeTracks,
    SubscribeTracksOk,
};
use moqt::proto::object::{ObjectHeader, TrackItem};
use moqt::proto::parameter::{RequestUpdateParameters, SubscribeTracksParameters};
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::{
    Error, MoQTSession, NamespaceEvent, NamespacePublishHandle, PublishNamespaceHandle,
    PublishedNamespace, Request, Runtime, SubscribeNamespaceHandle, SubscribeTracksHandle,
    TracksPublishHandle,
};
use rstest::rstest;

use Version::{Draft18, Draft22};

use super::fetch_tests::with_sessions;
use super::handle_tests::{code, give_up_after, join};
use super::runtime::timeout;
use crate::simulation::{Options, STRIDE};

const SECOND: Duration = Duration::from_secs(1);
const CANCELLED: ResetStreamErrorCode = ResetStreamErrorCode::CANCELLED;

/// `"a/b"` has two fields, and `""` has none.
fn namespace(text: &str) -> TrackNamespace {
    let fields = text.split('/').filter(|field| !field.is_empty());
    TrackNamespace::new(fields.map(str::to_owned))
}

fn came(text: &str) -> Option<NamespaceEvent> {
    Some(NamespaceEvent::Namespace(namespace(text)))
}

fn went(text: &str) -> Option<NamespaceEvent> {
    Some(NamespaceEvent::NamespaceDone(namespace(text)))
}

fn new_prefix(text: &str) -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_track_namespace_prefix(namespace(text))
}

async fn next_request(session: &MoQTSession) -> Request {
    session.next_request().await.unwrap().unwrap()
}

async fn published(
    client: &MoQTSession,
    server: &MoQTSession,
    text: &str,
) -> (PublishNamespaceHandle, PublishedNamespace) {
    let accept = async {
        match next_request(server).await {
            Request::PublishNamespace(request) => {
                assert_eq!(request.track_namespace, namespace(text));
                request.accept(PublishNamespaceOk::default()).unwrap()
            }
            other => panic!("{other:?}"),
        }
    };
    let publish = client.publish_namespace(PublishNamespace::new(namespace(text)));
    let (ours, theirs) = join(publish, accept).await;
    (ours.unwrap(), theirs)
}

async fn namespaces(
    client: &MoQTSession,
    server: &MoQTSession,
    prefix: &str,
) -> (SubscribeNamespaceHandle, NamespacePublishHandle) {
    let accept = async {
        match next_request(server).await {
            Request::SubscribeNamespace(request) => {
                assert_eq!(request.track_namespace_prefix, namespace(prefix));
                request.accept(SubscribeNamespaceOk::default()).unwrap()
            }
            other => panic!("{other:?}"),
        }
    };
    let subscribe = client.subscribe_namespace(SubscribeNamespace::new(namespace(prefix)));
    let (ours, theirs) = join(subscribe, accept).await;
    (ours.unwrap(), theirs)
}

async fn tracks(
    client: &MoQTSession,
    server: &MoQTSession,
    request: SubscribeTracks,
) -> (SubscribeTracksHandle, TracksPublishHandle) {
    let accept = async {
        match next_request(server).await {
            Request::SubscribeTracks(request) => {
                request.accept(SubscribeTracksOk::default()).unwrap()
            }
            other => panic!("{other:?}"),
        }
    };
    let (ours, theirs) = join(client.subscribe_tracks(request), accept).await;
    (ours.unwrap(), theirs)
}

fn cancelled(error: &Error) -> ResetStreamErrorCode {
    match error {
        Error::DeliveryCancelled(code) => *code,
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// PUBLISH_NAMESPACE

#[rstest]
fn a_namespace_until_one_side_ends_it(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        // The publisher withdraws it.
        let (ours, mut theirs) = published(client, server, "a/b").await;
        ours.publish_namespace_done();
        assert_eq!(theirs.closed().await.unwrap(), Some(CANCELLED));
        assert!(
            theirs
                .take_updates()
                .unwrap()
                .next()
                .await
                .unwrap()
                .is_none()
        );

        // The subscriber does not need it any more.
        let (mut ours, theirs) = published(client, server, "a/b").await;
        theirs.finish().unwrap();
        assert_eq!(ours.closed().await.unwrap(), None);

        let (mut ours, theirs) = published(client, server, "a/b").await;
        let going_away = ResetStreamErrorCode::GOING_AWAY;
        theirs.publish_namespace_cancel(going_away);
        assert_eq!(ours.closed().await.unwrap(), Some(going_away));

        let (mut ours, theirs) = published(client, server, "a/b").await;
        drop(theirs);
        let failed = ResetStreamErrorCode::INTERNAL_ERROR;
        assert_eq!(ours.closed().await.unwrap(), Some(failed));

        // An update has nothing but new tokens. If it is refused, that is the end.
        let (mut ours, mut theirs) = published(client, server, "a/b").await;
        let mut updates = theirs.take_updates().unwrap();
        for accept in [true, false] {
            let answer = async {
                let update = updates.next().await.unwrap().unwrap();
                if accept {
                    update.accept(RequestUpdateOk::default()).unwrap();
                }
            };
            let update = ours.request_update(RequestUpdateParameters::default());
            let (result, ()) = join(update, answer).await;
            assert_eq!(result.is_ok(), accept, "{result:?}");
        }
        assert_eq!(ours.closed().await.unwrap(), None);

        let (mut ours, _theirs) = published(client, server, "a/b").await;
        server.close().await;
        let error = ours.closed().await.unwrap_err();
        assert!(error.is_no_error(), "{error:?}");
    });
}

// ---------------------------------------------------------------------------
// SUBSCRIBE_NAMESPACE

#[rstest]
fn namespaces_come_and_go(
    #[values(Draft18, Draft22)] version: Version,
    #[values(0, 100)] lost_per_mille: u64,
) {
    let mut options = Options::new(version);
    options.down.lost_per_mille = lost_per_mille;
    options.up.lost_per_mille = lost_per_mille;
    with_sessions(&options, async |_, client, server| {
        let (mut ours, mut theirs) = namespaces(client, server, "live").await;
        theirs.namespace(&namespace("live/a")).unwrap();
        theirs.namespace(&namespace("live/b/c")).unwrap();
        theirs.namespace(&namespace("live")).unwrap();
        for expected in [came("live/a"), came("live/b/c"), came("live")] {
            assert_eq!(ours.next().await.unwrap(), expected);
        }
        theirs.namespace_done(&namespace("live/a")).unwrap();
        assert_eq!(ours.next().await.unwrap(), went("live/a"));
        // Mistakes of the publisher do not reach the peer.
        for wrong in ["other", "live/b/c", ""] {
            let error = theirs.namespace(&namespace(wrong)).unwrap_err();
            assert!(matches!(error, Error::Api(_)), "{wrong}: {error:?}");
        }
        assert!(theirs.namespace_done(&namespace("live/a")).is_err());

        // A new prefix.
        let mut updates = theirs.take_updates().unwrap();
        let answer = async {
            let update = updates.next().await.unwrap().unwrap();
            assert_eq!(update.params, new_prefix("live/b"));
            update.accept(RequestUpdateOk::default()).unwrap();
            theirs.namespace_done(&namespace("live/b/c")).unwrap();
            theirs.namespace(&namespace("live/b/d")).unwrap();
        };
        let (result, ()) = join(ours.request_update(new_prefix("live/b")), answer).await;
        result.unwrap();
        assert_eq!(ours.next().await.unwrap(), went("live/b/c"));
        assert_eq!(ours.next().await.unwrap(), came("live/b/d"));
        theirs.finish().unwrap();
        assert_eq!(ours.next().await.unwrap(), None);
        assert_eq!(ours.next().await.unwrap(), None);
    });
}

#[rstest]
fn ends_of_a_subscription_to_namespaces(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            // Not in good order.
            let (mut ours, mut theirs) = namespaces(client, server, "").await;
            theirs.namespace(&namespace("a")).unwrap();
            assert_eq!(ours.next().await.unwrap(), came("a"));
            drop(theirs);
            let error = ours.next().await.unwrap_err();
            assert_eq!(cancelled(&error), ResetStreamErrorCode::INTERNAL_ERROR);

            // The subscriber has enough.
            let (ours, mut theirs) = namespaces(client, server, "").await;
            ours.unsubscribe_namespace(ResetStreamErrorCode::GOING_AWAY);
            let code = theirs.closed().await.unwrap();
            assert_eq!(code, Some(ResetStreamErrorCode::GOING_AWAY));
            let error = theirs.namespace(&namespace("a")).unwrap_err();
            assert_eq!(cancelled(&error), ResetStreamErrorCode::GOING_AWAY);
            theirs.finish().unwrap(); // Too late, but no mistake.

            // It has to go to another server, and does not.
            let (mut ours, mut theirs) = namespaces(client, server, "").await;
            theirs
                .goaway(Goaway::new("moqt://other/", Some(SECOND)))
                .unwrap();
            let begin = simulation.runtime.now();
            let error = ours.next().await.unwrap_err();
            assert_eq!(cancelled(&error), ResetStreamErrorCode::GOING_AWAY);
            assert!(simulation.runtime.now() >= begin + SECOND);

            // The session ends.
            let (mut ours, mut theirs) = namespaces(client, server, "").await;
            server.close().await;
            let error = ours.next().await.unwrap_err();
            assert!(matches!(error, Error::Closed { by_peer: true, .. }));
            let error = theirs.closed().await.unwrap_err();
            assert!(matches!(error, Error::Closed { by_peer: false, .. }));
        },
    );
}

#[rstest]
fn requests_about_namespaces_that_are_refused(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let reject = async {
            for _ in 0..3 {
                let error = RequestError::new(RequestErrorCode::UNAUTHORIZED, "not for you");
                next_request(server).await.reject(error).unwrap();
            }
        };
        let ask = async {
            let publish = PublishNamespace::new(namespace("a"));
            let publish = client.publish_namespace(publish).await.unwrap_err();
            let subscribe = SubscribeNamespace::new(namespace("a"));
            let subscribe = client.subscribe_namespace(subscribe).await.unwrap_err();
            let tracks = SubscribeTracks::new(namespace("a"));
            let tracks = client.subscribe_tracks(tracks).await.unwrap_err();
            for error in [publish, subscribe, tracks] {
                assert_eq!(code(&error), RequestErrorCode::UNAUTHORIZED);
            }
        };
        join(ask, reject).await;

        // Dropped is refused.
        let publish = client.publish_namespace(PublishNamespace::new(namespace("a")));
        let forget = async { drop(next_request(server).await) };
        let (result, ()) = join(publish, forget).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::UNINTERESTED);
        let subscribe = client.subscribe_namespace(SubscribeNamespace::new(namespace("a")));
        let forget = async { drop(next_request(server).await) };
        let (result, ()) = join(subscribe, forget).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::NOT_SUPPORTED);

        // Nobody has to ask the application about these.
        let _open = namespaces(client, server, "a/b").await;
        for prefix in ["a", "a/b", "a/b/c"] {
            let subscribe = SubscribeNamespace::new(namespace(prefix));
            let error = client.subscribe_namespace(subscribe).await.unwrap_err();
            assert!(matches!(error, Error::Api(_)), "{prefix}: {error:?}");
        }
        let subscribe = SubscribeNamespace::new(namespace(".session"));
        let error = client.subscribe_namespace(subscribe).await.unwrap_err();
        assert_eq!(code(&error), RequestErrorCode::DOES_NOT_EXIST);
    });
}

/// The limit is for what the peer has not read, and not for all there ever was. The transport
/// has to say what it has written.
#[rstest]
fn a_subscription_to_namespaces_that_lasts(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.server.settings.max_namespace_bytes = 5000;
    options.client.settings.max_namespace_bytes = 5000;
    with_sessions(&options, async |_, client, server| {
        let (mut ours, mut theirs) = namespaces(client, server, "live").await;
        for id in 0..200 {
            let name = format!("live/{id}/{}", "x".repeat(100));
            theirs.namespace(&namespace(&name)).unwrap();
            assert_eq!(ours.next().await.unwrap(), came(&name));
            theirs.namespace_done(&namespace(&name)).unwrap();
            assert_eq!(ours.next().await.unwrap(), went(&name));
        }
    });
}

/// Everything is given up after each poll, and the session is as good as before.
#[rstest]
fn namespaces_that_are_dropped_at_every_await(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(
        &Options::new(version),
        async |simulation, client, server| {
            for polls in (0..).step_by(STRIDE) {
                let whole = async {
                    let (_ours, _theirs) = published(client, server, "a").await;
                    let (mut ours, mut theirs) = namespaces(client, server, "a").await;
                    let request = SubscribeTracks::new(namespace("a"));
                    let (mut all, mut skips) = tracks(client, server, request).await;
                    theirs.namespace(&namespace("a/b")).unwrap();
                    assert_eq!(ours.next().await.unwrap(), came("a/b"));
                    let track = FullTrackName::new(namespace("a/b"), "c");
                    skips.publish_blocked(&track).unwrap();
                    assert_eq!(all.next_blocked().await.unwrap(), Some(track));
                };
                if give_up_after(polls, whole).await.is_some() {
                    assert!(polls > 5);
                    break;
                }
                // What was cancelled may still be on its way.
                simulation.runtime.sleep(Duration::from_millis(200)).await;
                while let Some(request) =
                    timeout(&simulation.runtime, Duration::ZERO, server.next_request()).await
                {
                    drop(request);
                }
            }
        },
    );
}

// ---------------------------------------------------------------------------
// SUBSCRIBE_TRACKS

/// Every track comes as a request of its own, with its data, and outlives this one.
#[rstest]
fn all_tracks_of_a_namespace(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let request = SubscribeTracks::new(namespace("live"));
        let (mut ours, mut theirs) = tracks(client, server, request).await;
        let track = |name| FullTrackName::new(namespace("live/a"), name);

        theirs.publish_blocked(&track("secret")).unwrap();
        let other = FullTrackName::new(namespace("other"), "a");
        assert!(theirs.publish_blocked(&other).is_err());
        assert_eq!(ours.next_blocked().await.unwrap(), Some(track("secret")));

        let publish = async {
            let mut publishers = Vec::new();
            for name in ["audio", "video"] {
                let publish = PublishRequest::new(track(name));
                publishers.push(server.publish(publish).await.unwrap());
            }
            publishers
        };
        let accept = async {
            let mut subscriptions = Vec::new();
            for name in ["audio", "video"] {
                let Request::Publish(request) = next_request(client).await else {
                    panic!("not a track");
                };
                assert_eq!(request.full_track_name, track(name));
                subscriptions.push(request.accept(PublishOk::default()).unwrap());
            }
            subscriptions
        };
        let (publishers, subscriptions) = join(publish, accept).await;
        theirs.finish().unwrap();
        assert_eq!(ours.next_blocked().await.unwrap(), None);
        drop(ours);

        for (mut publisher, mut subscription) in publishers.into_iter().zip(subscriptions) {
            let payload = Bytes::from_static(b"still here");
            let header = ObjectHeader::new(0, 0);
            publisher.datagram(header, payload, false).unwrap();
            let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
            publisher.publish_done(done.clone()).unwrap();
            let item = subscription.next().await.unwrap();
            assert!(matches!(item, Some(TrackItem::Datagram { .. })), "{item:?}");
            let item = subscription.next().await.unwrap();
            assert_eq!(item, Some(TrackItem::PublishDone(done)));
        }
    });
}

#[rstest]
fn a_subscription_to_tracks_that_changes(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let request = SubscribeTracks::new(namespace("live"))
            .with_params(SubscribeTracksParameters::default().with_forward(false));
        let (mut ours, mut theirs) = tracks(client, server, request).await;
        let mut updates = theirs.take_updates().unwrap();
        let mut params = new_prefix("live/a");
        if version == Draft22 {
            params.forward = Some(true);
        }
        let answer = async {
            let update = updates.next().await.unwrap().unwrap();
            assert_eq!(update.params, params);
            update.accept(RequestUpdateOk::default()).unwrap();
            let track = FullTrackName::new(namespace("live/a"), "b");
            theirs.publish_blocked(&track).unwrap();
            track
        };
        let (result, track) = join(ours.request_update(params.clone()), answer).await;
        result.unwrap();
        assert_eq!(ours.next_blocked().await.unwrap(), Some(track));

        // An update that is refused ends it.
        let refuse = async {
            let update = updates.next().await.unwrap().unwrap();
            let error = RequestError::new(RequestErrorCode::UNAUTHORIZED, "");
            update.reject(error).unwrap();
        };
        let (result, ()) = join(ours.request_update(new_prefix("b")), refuse).await;
        assert_eq!(code(&result.unwrap_err()), RequestErrorCode::UNAUTHORIZED);
        assert_eq!(ours.next_blocked().await.unwrap(), None);
        assert_eq!(theirs.closed().await.unwrap(), Some(CANCELLED));
    });
}
