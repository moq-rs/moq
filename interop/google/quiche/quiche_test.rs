//! `moqt` with the MoQT session of Google's QUICHE, over plain QUIC or over
//! WebTransport. The peer is `raw_moqt`: README.md says how to build it.
//!
//! QUICHE writes one format under both names, draft 22 but for some of FETCH. At draft 18
//! a Location Filter looks different, so there the tests do without.

#[path = "../../util/mod.rs"]
mod util;

use std::cmp::Reverse;
use std::iter::once;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use moqr::MoQForwarder;
use moqt::proto::code::{RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode};
use moqt::proto::filter::{LocationFilter, RangeFilter, to_fetch_range};
use moqt::proto::message::{
    Fetch, Goaway, PublishNamespace, PublishNamespaceOk, PublishOk, PublishRequest,
    PublishStateNotify, RequestError, RequestUpdateOk, SubscribeNamespace, SubscribeNamespaceOk,
    SubscribeOk, SubscribeRequest, SubscribeTracks, TrackStatus, TrackStatusOk,
};
use moqt::proto::object::ObjectStatus;
use moqt::proto::parameter::{
    AuthToken, FetchParameters, FillParameters, GroupOrder, RequestUpdateParameters,
    SubscribeTracksParameters,
};
use moqt::proto::property::{Extensions, PropertyValue, encode_properties};
use moqt::proto::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqt::proto::{Event, Version, property};
use moqt::{
    Error, MoQTSession, NamespaceEvent, NamespacePublishHandle, Request, RequestNotice,
    TrackPublisher,
};
use rstest::rstest;
use tokio::sync::mpsc;

use moqx::chat::{Chat, ChatEvent, Person};
use moqx::forwarder::Forwarder;
use util::{
    Certificate, Filtered, IS_WEB_TRANSPORT, Mode, Object, Peer, Receiver, RelayServer, Server,
    connect, connect_with, drafts, ensure_no_filters_go_to, fetch_all, fetch_filtered, fetchable,
    forward, free_port, in_time, little_room, programs, publish, publish_some, serve_fetch,
    serve_next, subscribe_filtered, test_track, track_name, write_range,
};

const GROUPS: u64 = 3;
/// As `raw_moqt` does it.
const INTERVAL: Duration = Duration::from_millis(60);
/// More than fits into any packet, and into the first flow control windows together.
const BIG: usize = 300_000;

/// The best one first.
const BOTH: &[Version] = &[Version::Draft22, Version::Draft18];
/// Of a track with properties.
const TRACK_PRIORITY: u8 = 200;

fn start(version: Version, mode: Mode, port: u16, args: &[&str]) -> Result<Peer> {
    start_with(&[version], mode, port, IS_WEB_TRANSPORT, args)
}

fn start_with(
    versions: &[Version],
    mode: Mode,
    port: u16,
    is_web_transport: bool,
    args: &[&str],
) -> Result<Peer> {
    let program = programs("QUICHE_BIN", "quiche").join("raw_moqt");
    let all = [
        format!("--versions={}", drafts("moqt-", versions)),
        format!("--mode={}", mode.name()),
        format!("--port={port}"),
        format!("--web_transport={is_web_transport}"),
    ];
    let filter = (!versions.contains(&Version::Draft22)).then_some("--filter=none");
    let args = filter.iter().chain(args).map(ToString::to_string);
    Peer::start(&program, all.into_iter().chain(args))
}

/// QUICHE as the server.
async fn serve(version: Version, mode: Mode, args: &[&str]) -> Result<(Peer, MoQTSession)> {
    let (peer, session) = serve_with(&[version], &[version], mode, args).await?;
    Ok((peer, session?))
}

async fn serve_with(
    theirs: &[Version],
    ours: &[Version],
    mode: Mode,
    args: &[&str],
) -> Result<(Peer, Result<MoQTSession>)> {
    let (port, certificate) = (free_port()?, Certificate::new()?);
    let cert = format!("--certificate_file={}", certificate.cert.display());
    let key = format!("--key_file={}", certificate.key.display());
    let mut all = vec!["--role=server", &cert, &key];
    all.extend(args);
    let mut peer = start_with(theirs, mode, port, IS_WEB_TRANSPORT, &all)?;
    peer.wait_for("server: listening").await?;
    let session = connect(port, "/live", &certificate, ours).await;
    Ok((peer, session))
}

fn subscribe_request(version: Version) -> SubscribeRequest {
    let mut request = SubscribeRequest::new(track_name());
    if version == Version::Draft22 {
        request.params.filter = Some(LocationFilter::NextObject);
    }
    request
}

async fn accept_subscribe(session: &MoQTSession) -> Result<TrackPublisher> {
    let request = session.next_request().await?;
    let Some(Request::Subscribe(request)) = request else {
        anyhow::bail!("not a SUBSCRIBE: {request:?}");
    };
    ensure!(request.full_track_name == track_name());
    Ok(request.accept(SubscribeOk::default())?)
}

/// As `raw_moqt` prints it, but for the payload.
fn printed(object: &Object) -> String {
    let subgroup = object
        .subgroup
        .map_or("datagram".into(), |id| id.to_string());
    let status = if object.payload.is_empty() { 3 } else { 0 };
    let (group, id, length) = (object.group, object.id, object.payload.len());
    format!("({group}; {id}) subgroup {subgroup} status {status} length {length}")
}

/// Compares what QUICHE has printed with what we have sent.
fn assert_printed(lines: &[String], sent: &[Object]) {
    let received = lines
        .iter()
        .filter_map(|line| line.strip_prefix("sub: object "));
    let received = received.map(|line| line.split_once(" [").unwrap_or((line, "")));
    let (mut received, payloads): (Vec<_>, Vec<_>) = received.unzip();
    // Streams overtake each other.
    received.sort_unstable();
    let mut wanted: Vec<_> = sent.iter().map(printed).collect();
    wanted.sort_unstable();
    assert_eq!(received, wanted);
    for object in sent.iter().filter(|object| object.payload.len() < 40) {
        let text = format!("{}]", String::from_utf8_lossy(&object.payload));
        let has = payloads.iter().any(|payload| payload.starts_with(&text));
        assert!(has, "no {text}");
    }
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_subscribe(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, mode, &[]).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let received = Receiver::new(subscription).rest().await?;
        assert_eq!(received, test_track(mode, GROUPS, 0));
        session.close().await;
        peer.succeed().await?;
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_publishes(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=publish"];
        let mut peer = start(version, mode, server.port()?, &args)?;
        let session = server.accept().await?;
        let request = session.next_request().await?;
        let Some(Request::Publish(request)) = request else {
            anyhow::bail!("not a PUBLISH: {request:?}");
        };
        ensure!(request.full_track_name == track_name());
        let subscription = request.accept(PublishOk::default())?;
        let received = Receiver::new(subscription).rest().await?;
        assert_eq!(received, test_track(mode, GROUPS, 0));
        peer.succeed().await?;
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_subscribes(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe"];
        let mut peer = start(version, mode, server.port()?, &args)?;
        let session = server.accept().await?;
        let track = accept_subscribe(&session).await?;
        let objects = test_track(mode, GROUPS, 0);
        let published = publish(track, objects.clone(), true, INTERVAL).await?;
        assert_eq!(published.sent, objects);
        let lines = peer.succeed().await?;
        assert_printed(&lines, &objects);
        assert!(lines.contains(&"sub: publish done".to_owned()));
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_publish(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, mode, &[]).await?;
        let track = session.publish(PublishRequest::new(track_name())).await?;
        let objects = test_track(mode, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        peer.wait_for("sub: publish done").await?;
        session.close().await;
        assert_printed(&peer.succeed().await?, &objects);
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn large_objects(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo)] mode: Mode,
) -> Result<()> {
    let objects = test_track(mode, GROUPS, BIG);
    in_time(async {
        let (mut peer, session) = serve(version, mode, &[&format!("--big={BIG}")]).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let received = Receiver::new(subscription).rest().await?;
        assert!(received == objects, "not the same objects");
        session.close().await;
        peer.succeed().await?;

        let (mut peer, session) = serve(version, mode, &[]).await?;
        let track = session.publish(PublishRequest::new(track_name())).await?;
        publish(track, objects.clone(), true, INTERVAL).await?;
        peer.wait_for("sub: publish done").await?;
        session.close().await;
        assert_printed(&peer.succeed().await?, &objects);
        Ok(())
    })
    .await
}

/// QUICHE publishes 1,200 streams while we read nothing, so our session stops a lot of them, and
/// throws away the older half of what has ended. QUICHE goes on until the end of its track, and we
/// get the rest, with the newest objects.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_do_not_read(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        const GROUPS: u64 = 200;
        const BIG: usize = 20_000;
        let (port, certificate) = (free_port()?, Certificate::new()?);
        let args = [
            "--role=server".to_owned(),
            format!("--certificate_file={}", certificate.cert.display()),
            format!("--key_file={}", certificate.key.display()),
            format!("--groups={GROUPS}"),
            format!("--big={BIG}"),
            "--interval=2".to_owned(),
        ];
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut peer = start(version, Mode::Spo, port, &args)?;
        peer.wait_for("server: listening").await?;
        let mut config = little_room();
        config.settings.max_unread_streams = 20;
        config.settings.unread_stream_timeout = Duration::from_millis(200);
        let session = connect_with(port, "/live", &certificate, &[version], config).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        peer.wait_for("track: ended").await?;

        let received = Receiver::new(subscription).rest().await?;
        let objects = test_track(Mode::Spo, GROUPS, BIG);
        assert!((50..1100).contains(&received.len()), "{}", received.len());
        assert_eq!(received.last(), objects.last());
        let mut rest = objects.iter();
        assert!(
            received
                .iter()
                .all(|object| rest.any(|sent| sent == object))
        );
        session.close().await;
        let lines = peer.succeed().await?;
        assert!(!lines.contains(&"server: TIMEOUT".to_owned()), "{lines:?}");
        Ok(())
    })
    .await
}

/// QUICHE stops when we pause, and goes on where its track is then.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_pause_and_resume(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, mode, &["--groups=6"]).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let mut receiver = Receiver::new(subscription);
        let mut received = receiver.take(4).await?;

        let params = RequestUpdateParameters::default().with_forward(false);
        receiver.subscription().request_update(params).await?;
        // What was under way still comes, but no more than that.
        let pause = tokio::time::sleep(INTERVAL * 8);
        tokio::pin!(pause);
        let before = received.len();
        loop {
            tokio::select! {
                object = receiver.next() => received.push(object?.context("it has ended")?),
                () = &mut pause => break,
            }
        }
        let late = received.len() - before;
        assert!(late <= 2, "{late} objects while paused");

        let params = RequestUpdateParameters::default().with_forward(true);
        receiver.subscription().request_update(params).await?;
        let rest = receiver.rest().await?;
        let objects = test_track(mode, 6, 0);
        let missing = objects.len() - received.len() - rest.len();
        assert!(missing >= 4, "only {missing} objects are missing");
        // Then every object until the end.
        assert!(!rest.is_empty());
        assert!(objects.ends_with(&rest), "{rest:?}");
        session.close().await;
        peer.succeed().await?;
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_pauses(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe", "--pause_after=4"];
        let mut peer = start(version, mode, server.port()?, &args)?;
        let session = server.accept().await?;
        let track = accept_subscribe(&session).await?;
        let published = publish(track, test_track(mode, GROUPS, 0), true, INTERVAL).await?;
        assert_eq!(published.updates, 1);
        assert!((4..=8).contains(&published.sent.len()), "{published:?}");
        let lines = peer.succeed().await?;
        assert!(lines.contains(&"sub: update answered, ok 1".to_owned()));
        assert!(lines.contains(&"sub: publish done".to_owned()));
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_unsubscribe(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, Mode::Spg, &["--groups=100"]).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let mut receiver = Receiver::new(subscription);
        receiver.take(3).await?;
        drop(receiver);
        // The session goes on: another subscription works.
        let subscription = session.subscribe(subscribe_request(version)).await?;
        Receiver::new(subscription).take(3).await?;
        session.close().await;
        peer.succeed().await?;
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_unsubscribes(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe", "--objects=4"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let track = accept_subscribe(&session).await?;
        let published = publish(track, test_track(Mode::Spg, 100, 0), true, INTERVAL).await?;
        assert!(published.is_cancelled);
        assert!((4..=8).contains(&published.sent.len()), "{published:?}");
        peer.succeed().await?;
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn an_unknown_track_is_refused(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, Mode::Spg, &[]).await?;
        let unknown = FullTrackName::new(TrackNamespace::new(["nobody"]), "date");
        let result = session.subscribe(SubscribeRequest::new(unknown)).await;
        let Err(Error::Request(error)) = result else {
            anyhow::bail!("not refused: {result:?}");
        };
        assert_eq!(error.error_code, RequestErrorCode::DOES_NOT_EXIST);
        // Only the request has failed.
        let _subscription = session.subscribe(subscribe_request(version)).await?;
        session.close().await;
        peer.succeed().await?;

        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let request = session.next_request().await?.context("no request")?;
        let code = RequestErrorCode::DOES_NOT_EXIST;
        request.reject(RequestError::new(code, "no such track"))?;
        let lines = peer.succeed().await?;
        let refused = "sub: refused, code 16, no such track";
        assert!(lines.contains(&refused.to_owned()), "{lines:?}");
        Ok(())
    })
    .await
}

/// QUICHE writes the filter of draft 22 even at draft 18, where the same bytes mean
/// something else. Such a SUBSCRIBE must not get anywhere.
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn the_filter_of_quiche_at_draft_18_is_refused() -> Result<()> {
    in_time(async {
        let server = Server::new(&[Version::Draft18])?;
        let args = ["--role=client", "--action=subscribe", "--filter=next"];
        let mut peer = start(Version::Draft18, Mode::Spg, server.port()?, &args)?;
        // It may come together with SETUP.
        let result = match server.accept().await {
            Ok(session) => session.next_request().await.map_err(anyhow::Error::from),
            Err(error) => Err(error),
        };
        println!("{result:?}");
        let result = result.map_err(|error| error.downcast::<Error>());
        assert!(matches!(
            result,
            Err(Ok(Error::Closed { by_peer: false, .. }))
        ));
        let (status, _) = peer.finish().await?;
        assert!(!status.success());
        Ok(())
    })
    .await
}

/// Each side knows both drafts, or only one of them.
#[rstest]
#[case(BOTH, BOTH, Version::Draft22)]
#[case(BOTH, &[Version::Draft18], Version::Draft18)]
#[case(BOTH, &[Version::Draft22], Version::Draft22)]
#[case(&[Version::Draft18], BOTH, Version::Draft18)]
#[case(&[Version::Draft22], BOTH, Version::Draft22)]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn the_version_is_negotiated(
    #[case] ours: &[Version],
    #[case] theirs: &[Version],
    #[case] chosen: Version,
) -> Result<()> {
    in_time(async {
        let objects = test_track(Mode::Spg, GROUPS, 0);
        let (mut peer, session) = serve_with(theirs, ours, Mode::Spg, &[]).await?;
        let session = session?;
        assert_eq!(session.version(), chosen);
        let subscription = session.subscribe(subscribe_request(chosen)).await?;
        assert_eq!(Receiver::new(subscription).rest().await?, objects);
        session.close().await;
        peer.succeed().await?;

        // Over plain QUIC their client offers one version only.
        if IS_WEB_TRANSPORT || theirs.len() == 1 {
            let server = Server::new(ours)?;
            let args = ["--role=client", "--action=subscribe", "--filter=none"];
            let port = server.port()?;
            let mut peer = start_with(theirs, Mode::Spg, port, IS_WEB_TRANSPORT, &args)?;
            let session = server.accept().await?;
            assert_eq!(session.version(), chosen);
            let track = accept_subscribe(&session).await?;
            publish(track, objects.clone(), true, INTERVAL).await?;
            assert_printed(&peer.succeed().await?, &objects);
        }
        Ok(())
    })
    .await
}

#[rstest]
#[case(Version::Draft18, Version::Draft22)]
#[case(Version::Draft22, Version::Draft18)]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn no_common_version_is_no_session(
    #[case] ours: Version,
    #[case] theirs: Version,
) -> Result<()> {
    in_time(async {
        let (_peer, session) = serve_with(&[theirs], &[ours], Mode::Spg, &[]).await?;
        assert!(session.is_err(), "{session:?}");

        let server = Server::new(&[ours])?;
        let args = ["--role=client", "--action=subscribe", "--seconds=3"];
        let mut peer = start(theirs, Mode::Spg, server.port()?, &args)?;
        tokio::select! {
            accepted = server.accept() => assert!(accepted.is_err(), "{accepted:?}"),
            ended = peer.finish() => assert!(!ended?.0.success()),
        }
        Ok(())
    })
    .await
}

/// 2/3, from which most filters begin.
const START: AbsoluteLocation = AbsoluteLocation::new(2, 3);

/// QUICHE understands our filters, and we understand QUICHE's. Only at draft 22, because
/// it does not know those of draft 18.
#[rstest]
#[case("none", None, "none")]
#[case("next", Some(LocationFilter::NextObject), "next object")]
#[case("relative", Some(LocationFilter::RelativeStart(2)), "relative start 2")]
#[case("start", Some(LocationFilter::AbsoluteStart(START)), "from (2; 3) to")]
#[case(
    "group_end",
    Some(LocationFilter::AbsoluteStartGroupEnd { start: START, end_group: 4 }),
    "from (2; 3) to 4/end"
)]
#[case(
    "range",
    Some(LocationFilter::AbsoluteRange { start: START, end: AbsoluteLocation::new(5, 1) }),
    "from (2; 3) to 5/1"
)]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn filters(
    #[case] name: &str,
    #[case] filter: Option<LocationFilter>,
    #[case] text: &str,
) -> Result<()> {
    in_time(async {
        let version = Version::Draft22;
        // Everything that lies in the range, of a track that begins now.
        let first = if text.starts_with("from") {
            START
        } else {
            AbsoluteLocation::new(0, 0)
        };
        let last = match filter {
            Some(LocationFilter::AbsoluteStartGroupEnd { end_group, .. }) => {
                AbsoluteLocation::new(end_group, u64::MAX)
            }
            Some(LocationFilter::AbsoluteRange { end, .. }) => end,
            _ => AbsoluteLocation::new(u64::MAX, 0),
        };
        let is_wanted = |object: &Object| (first..=last).contains(&object.location());
        let objects = test_track(Mode::Spg, 7, 0);
        let mut wanted = objects.clone();
        wanted.retain(is_wanted);

        let (mut peer, session) = serve(version, Mode::Spg, &["--groups=7"]).await?;
        let mut request = SubscribeRequest::new(track_name());
        request.params.filter = filter;
        let subscription = session.subscribe(request).await?;
        peer.wait_for(&format!("a subscriber, filter {text}"))
            .await?;
        assert_eq!(Receiver::new(subscription).rest().await?, wanted);
        session.close().await;
        peer.succeed().await?;

        let server = Server::new(&[version])?;
        let name = format!("--filter={name}");
        let args = ["--role=client", "--action=subscribe", &name];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        assert_eq!(request.params.filter, filter);
        let track = request.accept(SubscribeOk::default())?;
        publish_some(track, objects, is_wanted, true, INTERVAL).await?;
        assert_printed(&peer.succeed().await?, &wanted);
        Ok(())
    })
    .await
}

/// What else a subscriber can ask for.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn parameters(#[values(Version::Draft18, Version::Draft22)] version: Version) -> Result<()> {
    let mut request = subscribe_request(version);
    let params = &mut request.params;
    params.priority = Some(7);
    params.group_order = Some(GroupOrder::NewestFirst);
    params.object_delivery_timeout = Some(Duration::from_millis(700));
    params.subgroup_delivery_timeout = Some(Duration::from_millis(900));
    params.auth_tokens = vec![AuthToken::UseValue {
        token_type: 0,
        token_value: "secret".into(),
    }];
    in_time(async {
        let (mut peer, session) = serve(version, Mode::Spg, &[]).await?;
        let _subscription = session.subscribe(request.clone()).await?;
        let text = "priority 7 order 2 object timeout 700 subgroup timeout 900 token secret";
        peer.wait_for(text).await?;
        session.close().await;
        peer.succeed().await?;

        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe", "--parameters=true"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(received)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        let mut params = received.params.clone();
        // QUICHE may write what is the default.
        params.forward = params.forward.filter(|forward| !forward);
        params.include_properties = None;
        assert_eq!(params, request.params);
        let track = received.accept(SubscribeOk::default())?;
        let objects = test_track(Mode::Spg, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        assert_printed(&peer.succeed().await?, &objects);
        Ok(())
    })
    .await
}

fn track_properties() -> Result<Extensions> {
    let priority = PropertyValue::Integer(TRACK_PRIORITY.into());
    Ok(encode_properties([(
        property::DEFAULT_PUBLISHER_PRIORITY,
        priority,
    )])?)
}

/// As `raw_moqt` does it.
fn with_properties(mode: Mode) -> Result<Vec<Object>> {
    let mut objects = test_track(mode, GROUPS, 0);
    for object in &mut objects {
        object.priority = (object.group % 2 == 1).then_some(TRACK_PRIORITY + 1);
        if object.status == ObjectStatus::Normal {
            let bytes = format!("p{}", object.id).into();
            object.extensions = encode_properties([
                (0x100, PropertyValue::Integer(1000 + object.id)),
                (0x101, PropertyValue::Bytes(bytes)),
            ])?;
        }
    }
    Ok(objects)
}

/// Properties of the track and of its objects, and priorities, both ways.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn properties(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let wanted = with_properties(mode)?;
        let (mut peer, session) = serve(version, mode, &["--properties=true"]).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let ok = subscription.subscribe_ok().context("no SUBSCRIBE_OK")?;
        assert_eq!(ok.extensions, track_properties()?);
        let mut received = Receiver::new(subscription).rest().await?;
        for object in &mut received {
            // Whether it was written or left out.
            object.priority = object
                .priority
                .filter(|priority| *priority != TRACK_PRIORITY);
        }
        assert_eq!(received, wanted);
        session.close().await;
        peer.succeed().await?;

        let (mut peer, session) = serve(version, mode, &[]).await?;
        let request = PublishRequest::new(track_name()).with_extensions(track_properties()?);
        let track = session.publish(request).await?;
        publish(track, wanted.clone(), true, INTERVAL).await?;
        peer.wait_for("sub: publish done").await?;
        session.close().await;
        let lines = peer.succeed().await?;
        assert_printed(&lines, &wanted);
        for object in wanted {
            let (group, id) = (object.group, object.id);
            let priority = object.priority.unwrap_or(TRACK_PRIORITY);
            let mut end = format!("priority {priority} properties");
            if object.status == ObjectStatus::Normal {
                end += &format!(" 100={} 101=p{id}", 1000 + id);
            }
            let begin = format!("sub: object ({group}; {id}) ");
            let line = lines.iter().find(|line| line.starts_with(&begin));
            assert!(
                line.is_some_and(|line| line.ends_with(&end)),
                "{line:?}: {end}"
            );
        }
        Ok(())
    })
    .await
}

/// After GOAWAY there are no new requests, but the track goes on until its end.
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_goes_away() -> Result<()> {
    in_time(async {
        let version = Version::Draft22;
        let (mut peer, session) = serve(version, Mode::Spg, &["--goaway_after=4"]).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let mut receiver = Receiver::new(subscription);
        let mut received = receiver.take(4).await?;
        let event = session.next_event().await?;
        let Some(Event::Goaway(goaway)) = event else {
            anyhow::bail!("not a GOAWAY: {event:?}");
        };
        println!("{goaway:?}");
        assert_eq!(goaway.new_session_uri, "");
        let result = session.subscribe(subscribe_request(version)).await;
        assert!(matches!(result, Err(Error::Api(_))), "{result:?}");
        received.extend(receiver.rest().await?);
        assert_eq!(received, test_track(Mode::Spg, GROUPS, 0));
        session.close().await;
        peer.succeed().await?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_go_away() -> Result<()> {
    in_time(async {
        let version = Version::Draft22;
        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let track = accept_subscribe(&session).await?;
        let objects = test_track(Mode::Spg, GROUPS, 0);
        let timeout = Some(Duration::from_secs(10));
        let uri = "moqt://localhost:1/other";
        // It is over when the only request has ended.
        let goaway = session.goaway(Goaway::new(uri, timeout));
        let publish = publish(track, objects.clone(), true, INTERVAL);
        let (published, gone) = tokio::join!(publish, goaway);
        assert_eq!(published?.sent, objects);
        // Over plain QUIC, `raw_moqt` ends the connection without a code of MoQT.
        assert!(
            matches!(gone, Ok(()) | Err(Error::Transport(_))),
            "{gone:?}"
        );
        // Who is first to close is open, and `raw_moqt` calls it an error if we are.
        let (_, lines) = peer.finish().await?;
        assert_printed(&lines, &objects);
        let wanted = format!("session: GOAWAY [{uri}] timeout 10000");
        assert!(lines.contains(&wanted), "{lines:?}");
        Ok(())
    })
    .await
}

/// At draft 18, GOAWAY has a Request ID at the end. QUICHE writes and reads it without one,
/// as at draft 22. So whoever gets it closes the session.
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn goaway_differs_at_draft_18() -> Result<()> {
    in_time(async {
        let version = Version::Draft18;
        let (_peer, session) = serve(version, Mode::Spg, &["--goaway_after=2"]).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let received = Receiver::new(subscription).rest().await;
        println!("{received:?}");
        let event = session.next_event().await;
        assert!(
            matches!(event, Err(Error::Closed { by_peer: false, .. })),
            "{event:?}"
        );

        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let _track = accept_subscribe(&session).await?;
        // If SUBSCRIBE_OK is in the same packet, QUICHE crashes: it has given up its visitor.
        peer.wait_for("sub: accepted").await?;
        let gone = session.goaway(Goaway::new("", None)).await;
        assert!(gone.is_err());
        peer.wait_for("Control message has excess data").await?;
        Ok(())
    })
    .await
}

/// With a mebibyte in the middle, so that it does not fit into one window.
const HUGE: usize = 1 << 20;

fn fetch_request(filter: LocationFilter) -> Fetch {
    Fetch::new(track_name()).with_params(FetchParameters::default().with_filter(filter))
}

/// What each object has of its own. QUICHE always writes the priority into a FETCH.
fn without_priority(objects: &[Object]) -> Vec<Object> {
    let mut objects = objects.to_vec();
    for object in &mut objects {
        object.priority = None;
    }
    objects
}

/// QUICHE has the whole track, and we fetch all of it, a part, and what is not there. Only at
/// draft 18, because QUICHE writes FETCH as in draft 18 even at draft 22.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_fetch(#[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode) -> Result<()> {
    in_time(async {
        let big = if mode == Mode::Datagram { 0 } else { HUGE };
        let huge = format!("--big={HUGE}");
        let args = ["--complete=true", "--groups=7", &huge];
        let (mut peer, session) = serve(Version::Draft18, mode, &args).await?;
        let objects = test_track(mode, 7, big);
        let last = objects.last().context("no objects")?.location();
        let whole = LocationFilter::None;
        let mut fetch = session.fetch(fetch_request(whole))?;
        let received = fetch_all(&mut fetch).await?;
        assert!(without_priority(&received) == fetchable(&objects));
        let ok = fetch.fetch_ok().await?;
        assert_eq!((ok.end_location, ok.end_of_track), (last, true));

        let end = AbsoluteLocation::new(5, 1);
        let is_wanted = |object: &Object| (START..=end).contains(&object.location());
        let mut wanted = fetchable(&objects);
        wanted.retain(is_wanted);
        let range = LocationFilter::AbsoluteRange { start: START, end };
        let mut fetch = session.fetch(fetch_request(range))?;
        let received = fetch_all(&mut fetch).await?;
        assert!(without_priority(&received) == wanted);
        let ok = fetch.fetch_ok().await?;
        assert_eq!((ok.end_location, ok.end_of_track), (end, false));

        // The newest group first, but forwards in each.
        let mut backwards = fetch_request(range);
        backwards.params.group_order = Some(GroupOrder::NewestFirst);
        wanted.sort_by_key(|object| (Reverse(object.group), object.id));
        let received = fetch_all(&mut session.fetch(backwards)?).await?;
        assert!(without_priority(&received) == wanted);

        let behind = LocationFilter::AbsoluteStart(AbsoluteLocation::new(9, 0));
        let result = session.fetch(fetch_request(behind))?.next().await;
        let Err(Error::Request(error)) = result else {
            anyhow::bail!("{result:?}");
        };
        assert_eq!(error.error_code, RequestErrorCode::INVALID_RANGE);
        // One that we give up does not disturb the next one.
        drop(session.fetch(fetch_request(whole))?);
        let mut fetch = session.fetch(fetch_request(whole))?;
        fetch.fetch_ok().await?;
        if big > 0 {
            // Long before the end. The priority can change, and QUICHE answers that.
            let params = RequestUpdateParameters::default().with_priority(3);
            fetch.request_update(params).await?;
        }
        let received = fetch_all(&mut fetch).await?;
        assert_eq!(received.len(), fetchable(&objects).len());
        session.close().await;
        peer.succeed().await?;
        Ok(())
    })
    .await
}

#[rstest]
#[case("none", AbsoluteLocation::new(0, 0), AbsoluteLocation::new(6, 5))]
#[case("group_end", START, AbsoluteLocation::new(4, u64::MAX))]
#[case("range", START, AbsoluteLocation::new(5, 1))]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_fetches(
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
    #[case] filter: &str,
    #[case] first: AbsoluteLocation,
    #[case] last: AbsoluteLocation,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[Version::Draft18])?;
        let filter = format!("--filter={filter}");
        let args = ["--role=client", "--action=fetch", "--groups=7", &filter];
        let mut peer = start(Version::Draft18, mode, server.port()?, &args)?;
        let session = server.accept().await?;
        let Some(Request::Fetch(request)) = session.next_request().await? else {
            anyhow::bail!("not a FETCH");
        };
        assert_eq!(request.full_track_name, track_name());
        let big = if mode == Mode::Datagram { 0 } else { BIG };
        let objects = test_track(mode, 7, big);
        serve_fetch(request, &objects, track_properties()?, Duration::ZERO).await?;
        let lines = peer.succeed().await?;
        let mut wanted = fetchable(&objects);
        wanted.retain(|object| (first..=last).contains(&object.location()));
        let received = lines
            .iter()
            .filter_map(|line| line.strip_prefix("fetch: object "));
        let received = received.map(|line| line.split_once(" [").unwrap_or((line, "")).0);
        // A FETCH has one stream, so nothing overtakes anything.
        let received: Vec<_> = received.collect();
        let wanted: Vec<_> = wanted.iter().map(printed).collect();
        assert_eq!(received, wanted);
        assert!(lines.contains(&"fetch: end".to_owned()), "{lines:?}");
        let ok = lines
            .iter()
            .find(|line| line.starts_with("fetch: accepted"));
        let is_whole = last.group == 6;
        let wanted = format!("of track {}, properties e=200", u8::from(is_whole));
        assert!(ok.is_some_and(|ok| ok.ends_with(&wanted)), "{ok:?}");
        Ok(())
    })
    .await
}

/// At draft 22 the same bytes mean something else, so we close the session.
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn fetch_differs_at_draft_22() -> Result<()> {
    in_time(async {
        let server = Server::new(&[Version::Draft22])?;
        let args = ["--role=client", "--action=fetch"];
        let _peer = start(Version::Draft22, Mode::Spg, server.port()?, &args)?;
        // It may be over before we have the session.
        let request = async { anyhow::Ok(server.accept().await?.next_request().await?) };
        let error = request.await.err().context("the FETCH was taken")?;
        let is_violation = matches!(
            error.downcast_ref(),
            Some(Error::Closed { code, by_peer: false }) if *code == SessionCloseErrorCode::PROTOCOL_VIOLATION
        );
        assert!(is_violation, "{error:?}");
        Ok(())
    })
    .await
}

/// A track that has everything, one that nobody has asked for yet, and none.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn track_status(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let last = AbsoluteLocation::new(GROUPS - 1, 5);
        for largest in [None, Some(last)] {
            let complete = format!("--complete={}", largest.is_some());
            let args = ["--properties=true", complete.as_str()];
            let (mut peer, session) = serve(version, Mode::Spg, &args).await?;
            let ok = session.track_status(TrackStatus::new(track_name())).await?;
            assert_eq!(ok.largest, largest);
            assert_eq!(ok.track_properties, track_properties()?);
            let unknown = FullTrackName::new(TrackNamespace::new(["unknown"]), "x");
            let result = session.track_status(TrackStatus::new(unknown)).await;
            let Err(Error::Request(error)) = result else {
                anyhow::bail!("{result:?}");
            };
            assert_eq!(error.error_code, RequestErrorCode::DOES_NOT_EXIST);
            session.close().await;
            peer.succeed().await?;
        }

        let server = Server::new(&[version])?;
        let ask = || {
            let args = ["--role=client", "--action=track_status"];
            anyhow::Ok(start(version, Mode::Spg, server.port()?, &args)?)
        };
        let mut peer = ask()?;
        let session = server.accept().await?;
        let Some(Request::TrackStatus(request)) = session.next_request().await? else {
            anyhow::bail!("not a TRACK_STATUS");
        };
        assert_eq!(request.full_track_name, track_name());
        let ok = TrackStatusOk::default()
            .with_largest(last)
            .with_track_properties(track_properties()?);
        request.accept(ok)?;
        let lines = peer.succeed().await?;
        let wanted = "status: largest (2; 5), properties e=200".to_owned();
        assert!(lines.contains(&wanted), "{lines:?}");

        let mut peer = ask()?;
        let session = server.accept().await?;
        let Some(Request::TrackStatus(request)) = session.next_request().await? else {
            anyhow::bail!("not a TRACK_STATUS");
        };
        let code = RequestErrorCode::DOES_NOT_EXIST;
        request.reject(RequestError::new(code, "no such track"))?;
        let lines = peer.succeed().await?;
        let wanted = "status: refused, code 16, no such track".to_owned();
        assert!(lines.contains(&wanted), "{lines:?}");
        Ok(())
    })
    .await
}

/// QUICHE reads and writes the parameters of a fill, but has none itself. As the publisher it
/// leaves the fill out, and as the subscriber it does not want the stream. The live track is
/// complete in both cases. Only at draft 22, because at 18 a fill is a joining FETCH.
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_has_no_fills() -> Result<()> {
    in_time(async {
        let version = Version::Draft22;
        let fill = FillParameters::default().with_filter(LocationFilter::RelativeStart(1));
        let (mut peer, session) = serve(version, Mode::Spg, &[]).await?;
        let mut request = subscribe_request(version);
        request.params.fill = Some(fill.clone());
        let mut receiver = Receiver::new(session.subscribe(request).await?);
        assert_eq!(receiver.rest().await?, test_track(Mode::Spg, GROUPS, 0));
        assert_eq!(receiver.fills(), 0);
        session.close().await;
        peer.succeed().await?;

        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe", "--fill=true"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        assert_eq!(request.params.fill, Some(fill));
        let objects = test_track(Mode::Spg, GROUPS, 0);
        let (past, live) = objects.split_at(3);
        let mut ok = SubscribeOk::default();
        ok.largest = past.last().map(Object::location);
        let largest = ok.largest;
        let mut track = request.accept(ok)?;
        let stream = track.begin_fill(None).await?;
        let range = to_fetch_range(LocationFilter::None, largest).context("no range")?;
        let before_end = Duration::from_millis(100);
        let fill = write_range(stream, past, range, before_end);
        let (fill, published) = tokio::join!(fill, publish(track, live.to_vec(), true, INTERVAL));
        println!("{fill:?}");
        published?;
        assert_printed(&peer.succeed().await?, live);
        Ok(())
    })
    .await
}

/// QUICHE says that it has changed the subscription, and we say it. QUICHE does not tell its
/// application, but it closes the session if it cannot read the message.
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn publish_state_notify() -> Result<()> {
    in_time(async {
        let version = Version::Draft22;
        let (mut peer, session) = serve(version, Mode::Spg, &["--notify_after=3"]).await?;
        let mut subscription = session.subscribe(subscribe_request(version)).await?;
        let mut notices = subscription.take_notices()?;
        let mut receiver = Receiver::new(subscription);
        let (notice, received) = tokio::join!(notices.next(), receiver.rest());
        let Some(RequestNotice::PublishStateNotify(notify)) = notice? else {
            anyhow::bail!("not a PUBLISH_STATE_NOTIFY");
        };
        assert_eq!(notify.forward, Some(true));
        assert_eq!(notify.largest, Some(AbsoluteLocation::new(0, 2)));
        assert_eq!(received?, test_track(Mode::Spg, GROUPS, 0));
        session.close().await;
        peer.succeed().await?;

        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let mut track = accept_subscribe(&session).await?;
        let notify = PublishStateNotify::default()
            .with_forward(true)
            .with_filter(LocationFilter::AbsoluteStart(AbsoluteLocation::new(0, 0)));
        track.publish_state_notify(notify)?;
        let objects = test_track(Mode::Spg, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        assert_printed(&peer.succeed().await?, &objects);
        Ok(())
    })
    .await
}

/// A GOAWAY for one request, as the publisher and as the subscriber. It has no Request ID, so
/// it works at both drafts. QUICHE leaves everything as it is.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn goaway_for_one_request(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let objects = test_track(Mode::Spg, GROUPS, 0);
        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=subscribe"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let mut track = accept_subscribe(&session).await?;
        track.goaway(Goaway::new("moqt://localhost:1/other", None))?;
        publish(track, objects.clone(), true, INTERVAL).await?;
        assert_printed(&peer.succeed().await?, &objects);

        let (mut peer, session) = serve(version, Mode::Spg, &[]).await?;
        let mut subscription = session.subscribe(subscribe_request(version)).await?;
        subscription.goaway(Goaway::new("", None))?;
        assert_eq!(Receiver::new(subscription).rest().await?, objects);
        session.close().await;
        peer.succeed().await?;
        Ok(())
    })
    .await
}

/// `"a/b"` has two fields.
fn namespace(text: &str) -> TrackNamespace {
    TrackNamespace::new(text.split('/').map(str::to_owned))
}

fn came(text: &str) -> Option<NamespaceEvent> {
    Some(NamespaceEvent::Namespace(namespace(text)))
}

fn went(text: &str) -> Option<NamespaceEvent> {
    Some(NamespaceEvent::NamespaceDone(namespace(text)))
}

fn token(value: &'static str) -> Vec<AuthToken> {
    vec![AuthToken::UseValue {
        token_type: 0,
        token_value: value.into(),
    }]
}

fn refused<T: std::fmt::Debug>(result: Result<T, Error>, code: RequestErrorCode) {
    assert!(
        matches!(&result, Err(Error::Request(error)) if error.error_code == code),
        "{result:?}"
    );
}

/// Over plain QUIC, QUICHE writes the code of a reset as WebTransport does it in HTTP/3.
fn from_quiche(code: ResetStreamErrorCode) -> Option<ResetStreamErrorCode> {
    let first = if IS_WEB_TRANSPORT {
        0
    } else {
        0x52e4_a40f_a8db
    };
    Some(ResetStreamErrorCode::new(first + code.0))
}

/// What QUICHE has printed about namespaces, and nothing about sending.
fn namespace_lines(lines: &[String]) -> Vec<&str> {
    let lines = lines.iter().filter_map(|line| line.strip_prefix("ns: "));
    lines.filter(|line| !line.contains(" sent ")).collect()
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_publish_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, Mode::Spg, &[]).await?;
        let request = PublishNamespace::new(namespace("live/a")).with_auth_tokens(token("first"));
        let mut first = session.publish_namespace(request.clone()).await?;
        // The same one again, while there is the first.
        let again = session.publish_namespace(request).await;
        refused(again, RequestErrorCode::INTERNAL_ERROR);
        let params = RequestUpdateParameters::default().with_auth_tokens(token("second"));
        first.request_update(params).await?;
        let request = PublishNamespace::new(namespace("live/b"));
        let second = session.publish_namespace(request).await?;
        first.publish_namespace_done();
        peer.wait_for("PUBLISH_NAMESPACE_DONE live/a").await?;
        second.publish_namespace_done();
        peer.wait_for("PUBLISH_NAMESPACE_DONE live/b").await?;
        session.close().await;
        let wanted = [
            "PUBLISH_NAMESPACE live/a, forward 1 token first",
            "PUBLISH_NAMESPACE live/a, forward 1 token second",
            "PUBLISH_NAMESPACE live/b, forward 1",
            "PUBLISH_NAMESPACE_DONE live/a",
            "PUBLISH_NAMESPACE_DONE live/b",
        ];
        assert_eq!(namespace_lines(&peer.succeed().await?), wanted);
        Ok(())
    })
    .await
}

/// The code of QUICHE arrives.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_does_not_want_our_namespace(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (_peer, session) = serve(version, Mode::Spg, &["--cancel_namespaces=true"]).await?;
        let request = PublishNamespace::new(namespace("live"));
        let mut published = session.publish_namespace(request).await?;
        let code = published.closed().await?;
        assert_eq!(code, from_quiche(ResetStreamErrorCode::TOO_FAR_BEHIND));
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_publishes_a_namespace(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(false, true)] we_cancel: bool,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut args = vec!["--role=client", "--action=publish_namespace", "--ns=live/a"];
        if we_cancel {
            args.push("--until_cancelled=true");
        }
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let request = session.next_request().await?;
        let Some(Request::PublishNamespace(request)) = request else {
            anyhow::bail!("not a PUBLISH_NAMESPACE: {request:?}");
        };
        assert_eq!(request.track_namespace, namespace("live/a"));
        let mut published = request.accept(PublishNamespaceOk::default())?;
        let mut updates = published.take_updates()?;
        let update = updates.next().await?.context("no update")?;
        assert_eq!(update.params.auth_tokens, token("secret"));
        update.accept(RequestUpdateOk::default())?;
        let mut wanted = vec!["PUBLISH_NAMESPACE accepted", "REQUEST_UPDATE accepted"];
        if we_cancel {
            peer.wait_for("REQUEST_UPDATE accepted").await?;
            published.publish_namespace_cancel(ResetStreamErrorCode::CANCELLED);
            wanted.push("PUBLISH_NAMESPACE cancelled 1");
        } else {
            let code = published.closed().await?;
            assert_eq!(code, from_quiche(ResetStreamErrorCode::CANCELLED));
        }
        assert_eq!(namespace_lines(&peer.succeed().await?), wanted);
        Ok(())
    })
    .await
}

/// Our refusal, and the end of a refused request.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_refuse_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values("PUBLISH_NAMESPACE", "SUBSCRIBE_NAMESPACE")] name: &str,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let action = format!("--action={}", name.to_lowercase());
        let args = ["--role=client", &action];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let request = session.next_request().await?.context("no request")?;
        let code = RequestErrorCode::UNAUTHORIZED;
        request.reject(RequestError::new(code, "no"))?;
        let wanted = format!("{name} refused, code 1");
        assert_eq!(namespace_lines(&peer.succeed().await?), [wanted.as_str()]);
        Ok(())
    })
    .await
}

/// `raw_moqt` has "a" and "b/c" under any prefix, and soon only "b/c".
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_subscribe_to_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, Mode::Spg, &[]).await?;
        let request = SubscribeNamespace::new(namespace("live")).with_auth_tokens(token("secret"));
        let mut namespaces = session.subscribe_namespace(request).await?;
        for wanted in [came("live/a"), came("live/b/c"), went("live/a")] {
            assert_eq!(namespaces.next().await?, wanted);
        }
        let params =
            RequestUpdateParameters::default().with_track_namespace_prefix(namespace("later/on"));
        namespaces.request_update(params).await?;
        assert_eq!(namespaces.next().await?, came("later/on/d"));

        // Two at a time, if they have nothing in common.
        let request = SubscribeNamespace::new(namespace("other"));
        let mut others = session.subscribe_namespace(request).await?;
        assert_eq!(others.next().await?, came("other/a"));
        namespaces.unsubscribe_namespace(ResetStreamErrorCode::CANCELLED);
        peer.wait_for("the subscriber of live has gone").await?;
        assert_eq!(others.next().await?, came("other/b/c"));
        session.close().await;
        let lines = peer.succeed().await?;
        let lines = namespace_lines(&lines);
        assert_eq!(lines[0], "SUBSCRIBE_NAMESPACE live, forward 1 token secret");
        assert_eq!(lines[1], "new prefix later/on");
        Ok(())
    })
    .await
}

/// A FIN of QUICHE is the end in good order.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_ends_its_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, Mode::Spg, &["--end_namespaces=true"]).await?;
        let request = SubscribeNamespace::new(namespace("live"));
        let mut namespaces = session.subscribe_namespace(request).await?;
        for wanted in [came("live/a"), came("live/b/c"), went("live/a"), None] {
            assert_eq!(namespaces.next().await?, wanted);
        }
        // Now the prefix is free.
        peer.wait_for("the subscriber of live has gone").await?;
        let request = SubscribeNamespace::new(namespace("live/deeper"));
        let mut namespaces = session.subscribe_namespace(request).await?;
        assert_eq!(namespaces.next().await?, came("live/deeper/a"));
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_subscribes_to_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = [
            "--role=client",
            "--action=subscribe_namespace",
            "--ns=live",
            "--namespaces=3",
            "--new_prefix=later/on",
            "--parameters=true",
        ];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let mut subscriber = accept_subscribe_namespace(&session).await?;
        subscriber.namespace(&namespace("live/a"))?;
        subscriber.namespace(&namespace("live/b/c"))?;
        subscriber.namespace_done(&namespace("live/a"))?;
        let mut updates = subscriber.take_updates()?;
        let update = updates.next().await?.context("no update")?;
        let prefix = update.params.track_namespace_prefix.clone();
        assert_eq!(prefix, Some(namespace("later/on")));
        update.accept(RequestUpdateOk::default())?;
        subscriber.namespace(&namespace("later/on/d"))?;
        peer.wait_for("NAMESPACE d").await?;
        // QUICHE says nothing about a FIN.
        subscriber.cancel(ResetStreamErrorCode::GOING_AWAY);
        let wanted = [
            "SUBSCRIBE_NAMESPACE accepted",
            "NAMESPACE a",
            "NAMESPACE b/c",
            "NAMESPACE_DONE a",
            "REQUEST_UPDATE accepted",
            "NAMESPACE d",
            "end",
        ];
        assert_eq!(namespace_lines(&peer.succeed().await?), wanted);
        Ok(())
    })
    .await
}

async fn accept_subscribe_namespace(session: &MoQTSession) -> Result<NamespacePublishHandle> {
    let request = session.next_request().await?;
    let Some(Request::SubscribeNamespace(request)) = request else {
        anyhow::bail!("not a SUBSCRIBE_NAMESPACE: {request:?}");
    };
    ensure!(request.track_namespace_prefix == namespace("live"));
    ensure!(request.auth_tokens == token("secret"));
    Ok(request.accept(SubscribeNamespaceOk::default())?)
}

#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_unsubscribes_from_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = [
            "--role=client",
            "--action=subscribe_namespace",
            "--ns=live",
            "--namespaces=1",
            "--parameters=true",
        ];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let mut subscriber = accept_subscribe_namespace(&session).await?;
        subscriber.namespace(&namespace("live/a"))?;
        let code = subscriber.closed().await?;
        assert_eq!(code, from_quiche(ResetStreamErrorCode::CANCELLED));
        peer.succeed().await?;
        Ok(())
    })
    .await
}

/// QUICHE does not have SUBSCRIBE_TRACKS yet. The session goes on.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_refuses_subscribe_tracks(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (_peer, session) = serve(version, Mode::Spg, &[]).await?;
        let request = SubscribeTracks::new(namespace("live"));
        let result = session.subscribe_tracks(request).await;
        refused(result, RequestErrorCode::NOT_SUPPORTED);
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let received = Receiver::new(subscription).rest().await?;
        assert_eq!(received, test_track(Mode::Spg, GROUPS, 0));
        Ok(())
    })
    .await
}

fn relay() -> Result<(u16, Certificate, Peer)> {
    let (port, certificate) = (free_port()?, Certificate::new()?);
    let program = programs("QUICHE_BIN", "quiche").join("moqt_relay");
    let args = [
        format!("--port={port}"),
        format!("--certificate_file={}", certificate.cert.display()),
        format!("--key_file={}", certificate.key.display()),
    ];
    let relay = Peer::start(&program, args)?;
    Ok((port, certificate, relay))
}

/// QUICHE's own relay, between two sessions of ours. It has only WebTransport.
#[rstest]
#[tokio::test]
#[ignore = "needs moqt_relay"]
async fn through_the_relay_of_quiche(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    if !IS_WEB_TRANSPORT {
        return Ok(());
    }
    in_time(async {
        let (port, certificate, _relay) = relay()?;
        let publisher = connect(port, "/", &certificate, &[version]).await?;
        let subscriber = connect(port, "/", &certificate, &[version]).await?;
        let request = PublishNamespace::new(namespace("moq-date"));
        let first = publisher.publish_namespace(request).await?;
        let request = SubscribeNamespace::new(TrackNamespace::default());
        let mut namespaces = subscriber.subscribe_namespace(request).await?;
        assert_eq!(namespaces.next().await?, came("moq-date"));
        let request = PublishNamespace::new(namespace("live/b"));
        let second = publisher.publish_namespace(request).await?;
        assert_eq!(namespaces.next().await?, came("live/b"));

        let publish = async {
            let track = accept_subscribe(&publisher).await?;
            let objects = test_track(Mode::Spg, GROUPS, 0);
            anyhow::Ok(publish(track, objects, true, INTERVAL).await?)
        };
        let receive = async {
            let subscription = subscriber.subscribe(subscribe_request(version)).await?;
            anyhow::Ok(Receiver::new(subscription).rest().await?)
        };
        let (published, received) = tokio::try_join!(publish, receive)?;
        assert_eq!(received, published.sent);

        second.publish_namespace_done();
        assert_eq!(namespaces.next().await?, went("live/b"));
        drop(first);
        assert_eq!(namespaces.next().await?, went("moq-date"));
        Ok(())
    })
    .await
}

/// A track of QUICHE goes through our forwarder to QUICHE's subscribers at both drafts.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn we_forward_from_quiche_to_quiche(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let server = Server::new(BOTH)?;
        let forwarder = Forwarder::new(MoQForwarder::new(track_name()));
        let mut subscribers = Vec::new();
        for version in [Version::Draft18, Version::Draft22, Version::Draft22] {
            let args = ["--role=client", "--action=subscribe"];
            subscribers.push(start(version, mode, server.port()?, &args)?);
            serve_next(&forwarder, server.accept().await?).await?;
        }
        let args = ["--role=client", "--action=publish"];
        let mut publisher = start(from, mode, server.port()?, &args)?;
        let session = server.accept().await?;
        let request = session.next_request().await?;
        let Some(Request::Publish(request)) = request else {
            anyhow::bail!("not a PUBLISH: {request:?}");
        };
        let mut subscription = request.accept(PublishOk::default())?;
        forward(&forwarder, &mut subscription).await?;
        publisher.succeed().await?;
        for mut subscriber in subscribers {
            let lines = subscriber.succeed().await?;
            assert_printed(&lines, &test_track(mode, GROUPS, 0));
            assert!(lines.contains(&"sub: publish done".to_owned()));
        }
        Ok(())
    })
    .await
}

/// A user of QUICHE's chat. It has only WebTransport.
struct Alice {
    program: Peer,
    transcript: Transcript,
}

impl Alice {
    fn start(port: u16) -> Result<Self> {
        let transcript = Transcript::new();
        let program = programs("QUICHE_BIN", "quiche").join("moq_chat");
        let args = [
            "--disable_certificate_verification=true".to_owned(),
            format!("--output_file={}", transcript.0.display()),
            format!("https://127.0.0.1:{port}/moq-relay"),
            "alice".to_owned(),
            "room".to_owned(),
            "phone".to_owned(),
        ];
        Ok(Self {
            program: Peer::start(&program, args)?,
            transcript,
        })
    }

    /// Until she has gone.
    async fn chat(&mut self, bob: &Chat, events: &mut mpsc::Receiver<ChatEvent>) -> Result<()> {
        let person = Person::new("alice", "phone");
        assert_eq!(events.recv().await, Some(ChatEvent::Joined(person.clone())));
        while bob.listeners() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for line in ["hello alice", "how are you?"] {
            bob.say(line)?;
            self.transcript.wait_for(&format!("bob: {line}")).await?;
        }
        self.program.say("hello bob").await?;
        let said = ChatEvent::Said(person.clone(), "hello bob".to_owned());
        assert_eq!(events.recv().await, Some(said));
        self.program.say("/exit").await?;
        assert_eq!(events.recv().await, Some(ChatEvent::Left(person)));
        self.program.succeed().await?;
        Ok(())
    }
}

/// We are the server and the other user.
#[tokio::test]
#[ignore = "needs moq_chat"]
async fn we_chat() -> Result<()> {
    if !IS_WEB_TRANSPORT {
        return Ok(());
    }
    in_time(async {
        let server = Server::new(&[Version::Draft22])?;
        let mut alice = Alice::start(server.port()?)?;
        let session = server.accept().await?;
        let (sender, mut events) = mpsc::channel(16);
        let bob = Chat::new("room", "bob", "laptop", sender);
        let run = tokio::spawn({
            let bob = bob.clone();
            async move { bob.run(session).await }
        });
        alice.chat(&bob, &mut events).await?;
        // She is gone without a goodbye, so this may be an error.
        let _ = run.await?;
        Ok(())
    })
    .await
}

/// The same through QUICHE's relay.
#[tokio::test]
#[ignore = "needs moq_chat and moqt_relay"]
async fn we_chat_through_the_relay_of_quiche() -> Result<()> {
    if !IS_WEB_TRANSPORT {
        return Ok(());
    }
    in_time(async {
        let (port, certificate, _relay) = relay()?;
        let session = connect(port, "/", &certificate, &[Version::Draft22]).await?;
        let (sender, mut events) = mpsc::channel(16);
        let bob = Chat::new("room", "bob", "laptop", sender);
        let run = tokio::spawn({
            let bob = bob.clone();
            async move { bob.run(session).await }
        });
        Alice::start(port)?.chat(&bob, &mut events).await?;
        bob.leave()?;
        run.await??;
        Ok(())
    })
    .await
}

/// The file with what a user of the chat has read. It goes when this is dropped.
struct Transcript(PathBuf);

impl Transcript {
    fn new() -> Self {
        // Other tests of this program may be chatting too.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("moq-interop-{}-{next}-chat.txt", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    async fn wait_for(&self, text: &str) -> Result<()> {
        while !std::fs::read_to_string(&self.0).is_ok_and(|read| read.contains(text)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }
}

impl Drop for Transcript {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A server for WebTransport also takes clients that use plain QUIC.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn both_transports_on_one_port(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    if !IS_WEB_TRANSPORT {
        return Ok(());
    }
    in_time(async {
        let server = Server::new(BOTH)?;
        let objects = test_track(Mode::Spg, GROUPS, 0);
        for is_web_transport in [true, false] {
            let args = ["--role=client", "--action=subscribe"];
            let port = server.port()?;
            let mut peer = start_with(&[version], Mode::Spg, port, is_web_transport, &args)?;
            let session = server.accept().await?;
            assert_eq!(session.version(), version);
            let track = accept_subscribe(&session).await?;
            publish(track, objects.clone(), true, INTERVAL).await?;
            assert_printed(&peer.succeed().await?, &objects);
        }
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// Our relay, between programs of QUICHE

/// A track of QUICHE for its subscribers at both drafts, and for one of ours. QUICHE sends at once,
/// so they have to be there before, and wait.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn our_relay_from_quiche_to_quiche(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        // Until then, we have the track, and nothing in it.
        let holder = relay.connect().await?;
        let mut held = holder.publish(PublishRequest::new(track_name())).await?;
        let mut updates = held.take_updates()?;
        let mut subscribers = Vec::new();
        for version in [Version::Draft18, Version::Draft22, Version::Draft22] {
            let args = ["--role=client", "--action=subscribe"];
            let mut subscriber = start(version, mode, port, &args)?;
            loop {
                tokio::select! {
                    update = updates.next() => {
                        update?.context("no update")?.accept(RequestUpdateOk::default())?;
                    }
                    result = subscriber.wait_for("sub: accepted") => break result?,
                }
            }
            subscribers.push(subscriber);
        }
        let ours = relay.connect().await?;
        let ours = ours.subscribe(subscribe_request(Version::Draft22)).await?;

        // The newest publisher takes over.
        let args = ["--role=client", "--action=publish"];
        let mut publisher = start(from, mode, port, &args)?;
        let objects = test_track(mode, GROUPS, 0);
        assert_eq!(Receiver::new(ours).rest().await?, objects);
        publisher.succeed().await?;
        for mut subscriber in subscribers {
            let lines = subscriber.succeed().await?;
            assert_printed(&lines, &objects);
            assert!(lines.contains(&"sub: publish done".to_owned()));
        }
        Ok(())
    })
    .await
}

/// Nobody else notices that some of our subscribers have Range Filters: neither QUICHE's publisher
/// nor its subscriber.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn our_relay_filters_the_objects_of_quiche(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let holder = relay.connect().await?;
        let mut held = holder.publish(PublishRequest::new(track_name())).await?;
        let mut updates = held.take_updates()?;
        let args = ["--role=client", "--action=subscribe"];
        let mut subscriber = start(Version::Draft22, mode, port, &args)?;
        let subscribe = async {
            subscriber.wait_for("sub: accepted").await?;
            let mut subscribers = Vec::new();
            for filtered in [
                Filtered::new(vec![RangeFilter::object_id(0, [1..=1, 3..=3])?], |object| {
                    matches!(object.id, 1 | 3)
                }),
                Filtered::new(
                    vec![
                        RangeFilter::subgroup(0, once(2..=9))?,
                        RangeFilter::object_id(1, once(0..=0))?,
                    ],
                    |object| object.id == 0 || object.subgroup.is_some_and(|id| id >= 2),
                ),
                Filtered::new(vec![RangeFilter::object_id(0, once(1000..=1000))?], |_| {
                    false
                }),
            ] {
                let filters = filtered.filters.clone();
                let task = subscribe_filtered(&relay, track_name(), filters).await?;
                subscribers.push((filtered, task));
            }
            anyhow::Ok(subscribers)
        };
        let hold = async {
            loop {
                let update = updates.next().await?.context("no update")?;
                update.accept(RequestUpdateOk::default())?;
            }
        };
        let subscribers = tokio::select! {
            result = subscribe => result?,
            result = hold => return result,
        };

        let args = ["--role=client", "--action=publish"];
        let mut publisher = start(from, mode, port, &args)?;
        let objects = test_track(mode, GROUPS, 0);
        let session = relay.connect_with(&[Version::Draft22]).await?;
        // Nobody can say any more what is behind the last object with a payload.
        let fetchable_objects = fetchable(&objects);
        let last = fetchable_objects.last().context("no objects")?;
        let whole = LocationFilter::AbsoluteRange {
            start: AbsoluteLocation::new(0, 0),
            end: last.location(),
        };
        for (filtered, task) in subscribers {
            let wanted = filtered.of(&objects);
            assert_eq!(task.await??, wanted);
            let filters = filtered.filters;
            let received = fetch_filtered(&session, track_name(), whole, filters).await?;
            let ids = |objects: &[Object]| objects.iter().map(Object::location).collect::<Vec<_>>();
            assert_eq!(ids(&received), ids(&fetchable(&wanted)));
        }
        publisher.succeed().await?;
        assert_printed(&subscriber.succeed().await?, &objects);
        Ok(())
    })
    .await
}

/// The track of QUICHE has no such property, so only somebody without the filter hears of it.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn our_relay_does_not_offer_a_track_of_quiche(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
) -> Result<()> {
    const LEVEL: u64 = 0x100;
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let mut sessions = Vec::new();
        for filters in [
            vec![],
            vec![RangeFilter::track_property(0, LEVEL, once(1..=1))?],
        ] {
            let session = relay.connect_with(&[Version::Draft22]).await?;
            let request = SubscribeTracks::new(TrackNamespace::default())
                .with_params(SubscribeTracksParameters::default().with_range_filters(filters));
            let tracks = session.subscribe_tracks(request).await?;
            sessions.push((session, tracks));
        }
        let args = ["--role=client", "--action=publish"];
        let mut publisher = start(from, Mode::Spg, relay.port()?, &args)?;
        let Some(Request::Publish(request)) = sessions[0].0.next_request().await? else {
            anyhow::bail!("not a PUBLISH");
        };
        assert_eq!(request.full_track_name, track_name());
        let subscription = request.accept(PublishOk::default())?;
        assert!(!Receiver::new(subscription).rest().await?.is_empty());
        publisher.succeed().await?;

        let ours = relay.connect().await?;
        let request = PublishRequest::new(FullTrackName::new(namespace("live"), "ours"))
            .with_extensions(encode_properties([(LEVEL, PropertyValue::Integer(1))])?);
        let _track = ours.publish(request).await?;
        for (session, _) in &sessions {
            let Some(Request::Publish(request)) = session.next_request().await? else {
                anyhow::bail!("not a PUBLISH");
            };
            assert_eq!(request.full_track_name.track_namespace, namespace("live"));
        }
        Ok(())
    })
    .await
}

/// QUICHE knows the parameters, but it does not say that it takes any.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn quiche_gets_no_filters(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let (mut peer, session) = serve(version, Mode::Spg, &[]).await?;
        ensure_no_filters_go_to(&session).await?;
        let subscription = session.subscribe(subscribe_request(version)).await?;
        let received = Receiver::new(subscription).rest().await?;
        assert_eq!(received, test_track(Mode::Spg, GROUPS, 0));
        session.close().await;
        peer.succeed().await?;
        Ok(())
    })
    .await
}

/// Our own publisher, which says only that it has the namespace, and QUICHE's subscribers.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn our_relay_from_us_to_quiche(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Version::Draft18, Version::Draft22)] to: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let publisher = relay.connect_with(&[from]).await?;
        let request = PublishNamespace::new(track_name().track_namespace);
        let _namespace = publisher.publish_namespace(request).await?;
        let args = ["--role=client", "--action=subscribe"];
        let mut one = start(to, mode, relay.port()?, &args)?;
        let track = accept_subscribe(&publisher).await?;
        // There is only one subscription for both.
        let mut other = start(to, mode, relay.port()?, &args)?;
        for subscriber in [&mut one, &mut other] {
            subscriber.wait_for("sub: accepted").await?;
        }
        let big = if mode == Mode::Datagram { 0 } else { BIG };
        let objects = test_track(mode, GROUPS, big);
        publish(track, objects.clone(), true, INTERVAL).await?;
        for mut subscriber in [one, other] {
            let lines = subscriber.succeed().await?;
            assert_printed(&lines, &objects);
            assert!(lines.contains(&"sub: publish done".to_owned()));
        }
        Ok(())
    })
    .await
}

/// QUICHE has FETCH only as it was at draft 18. Our publisher may have another one. The second time,
/// all of it comes from the cache.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn our_relay_answers_a_fetch_of_quiche(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let publisher = relay.connect_with(&[from]).await?;
        let request = PublishNamespace::new(track_name().track_namespace);
        let _namespace = publisher.publish_namespace(request).await?;
        let big = if mode == Mode::Datagram { 0 } else { BIG };
        let objects = test_track(mode, 7, big);
        let serve = async {
            loop {
                match publisher.next_request().await? {
                    Some(Request::Fetch(request)) => {
                        let extensions = track_properties()?;
                        serve_fetch(request, &objects, extensions, Duration::ZERO).await?;
                    }
                    other => anyhow::bail!("not a FETCH: {other:?}"),
                }
            }
        };
        let fetch = async {
            for _ in 0..2 {
                let args = ["--role=client", "--action=fetch", "--groups=7"];
                let mut peer = start(Version::Draft18, mode, relay.port()?, &args)?;
                let lines = peer.succeed().await?;
                let received = lines
                    .iter()
                    .filter_map(|line| line.strip_prefix("fetch: object "));
                let received = received.map(|line| line.split_once(" [").unwrap_or((line, "")).0);
                let received: Vec<_> = received.collect();
                let wanted: Vec<_> = fetchable(&objects).iter().map(printed).collect();
                assert_eq!(received, wanted);
                assert!(lines.contains(&"fetch: end".to_owned()), "{lines:?}");
            }
            Ok(())
        };
        tokio::select! {
            result = serve => result,
            result = fetch => result,
        }
    })
    .await
}

/// One program of QUICHE publishes a namespace, and another one hears of it. So do we.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn our_relay_tells_quiche_of_namespaces(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Version::Draft18, Version::Draft22)] to: Version,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let args = [
            "--role=client",
            "--action=subscribe_namespace",
            "--ns=live",
            "--namespaces=2",
        ];
        let mut subscriber = start(to, Mode::Spg, port, &args)?;
        subscriber.wait_for("SUBSCRIBE_NAMESPACE accepted").await?;
        let session = relay.connect().await?;
        let request = SubscribeNamespace::new(namespace("live"));
        let mut namespaces = session.subscribe_namespace(request).await?;
        let args = ["--role=client", "--action=publish_namespace", "--ns=live/a"];
        let mut publisher = start(from, Mode::Spg, port, &args)?;
        // Read later, it would be left out: it goes at once.
        assert_eq!(namespaces.next().await?, came("live/a"));
        publisher.succeed().await?;
        assert_eq!(namespaces.next().await?, went("live/a"));
        let wanted = [
            "SUBSCRIBE_NAMESPACE accepted",
            "NAMESPACE a",
            "NAMESPACE_DONE a",
            "unsubscribes",
        ];
        assert_eq!(namespace_lines(&subscriber.succeed().await?), wanted);
        Ok(())
    })
    .await
}

/// QUICHE learns that nobody publishes the track, and what our publisher says about it.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn our_relay_answers_quiche(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let args = ["--role=client", "--action=subscribe"];
        let mut peer = start(version, Mode::Spg, port, &args)?;
        peer.wait_for("sub: refused, code 16").await?;

        let publisher = relay.connect().await?;
        let _track = publisher.publish(PublishRequest::new(track_name())).await?;
        let args = ["--role=client", "--action=track_status"];
        let mut peer = start(version, Mode::Spg, port, &args)?;
        // Nobody has the track now, so the relay has to ask.
        let Some(Request::TrackStatus(request)) = publisher.next_request().await? else {
            anyhow::bail!("not a TRACK_STATUS");
        };
        let ok = TrackStatusOk::default()
            .with_largest(AbsoluteLocation::new(4, 2))
            .with_track_properties(track_properties()?);
        request.accept(ok)?;
        let lines = peer.succeed().await?;
        let wanted = "status: largest (4; 2), properties e=200".to_owned();
        assert!(lines.contains(&wanted), "{lines:?}");
        Ok(())
    })
    .await
}

/// A user of QUICHE's chat, and one of us at draft 18.
#[tokio::test]
#[ignore = "needs moq_chat"]
async fn our_relay_with_a_chat() -> Result<()> {
    if !IS_WEB_TRANSPORT {
        return Ok(());
    }
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let session = relay.connect_with(&[Version::Draft18]).await?;
        let (sender, mut events) = mpsc::channel(16);
        let bob = Chat::new("room", "bob", "laptop", sender);
        let run = tokio::spawn({
            let bob = bob.clone();
            async move { bob.run(session).await }
        });
        Alice::start(relay.port()?)?.chat(&bob, &mut events).await?;
        bob.leave()?;
        run.await??;
        Ok(())
    })
    .await
}
