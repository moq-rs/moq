//! `moqt` with the MoQT session of Google's QUICHE, over plain QUIC or over
//! WebTransport. The peer is `raw_moqt`: README.md says how to build it.
//!
//! QUICHE writes one format under both names, draft 22 but for some of FETCH. At draft 18
//! a Location Filter looks different, so there the tests do without.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use moq_interop::{
    Certificate, IS_WEB_TRANSPORT, Mode, Object, Peer, Receiver, Server, connect, drafts,
    free_port, in_time, programs, publish, publish_some, test_track, track_name,
};
use moqt::proto::{
    AbsoluteLocation, AuthToken, Event, Extensions, FullTrackName, Goaway, GroupOrder,
    LocationFilter, ObjectStatus, PropertyValue, PublishOk, PublishRequest, RequestError,
    RequestErrorCode, RequestUpdateParameters, SubscribeOk, SubscribeRequest, TrackNamespace,
    Version, encode_properties, property,
};
use moqt::{Error, MoQSession, Request, TrackPublisher};
use rstest::rstest;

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
async fn serve(version: Version, mode: Mode, args: &[&str]) -> Result<(Peer, MoQSession)> {
    let (peer, session) = serve_with(&[version], &[version], mode, args).await?;
    Ok((peer, session?))
}

async fn serve_with(
    theirs: &[Version],
    ours: &[Version],
    mode: Mode,
    args: &[&str],
) -> Result<(Peer, Result<MoQSession>)> {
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

async fn accept_subscribe(session: &MoQSession) -> Result<TrackPublisher> {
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

        let mut params = RequestUpdateParameters::default();
        params.forward = Some(false);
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

        let mut params = RequestUpdateParameters::default();
        params.forward = Some(true);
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
        request.params.filter = filter.clone();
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
        let mut request = PublishRequest::new(track_name());
        request.extensions = track_properties()?;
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

/// The requests that we have not built yet are refused, each on its own. QUICHE writes FETCH
/// as at draft 18 even at draft 22, where the same bytes mean something else.
#[rstest]
#[tokio::test]
#[ignore = "needs raw_moqt"]
async fn other_requests_are_refused(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = ["--role=client", "--action=others"];
        let mut peer = start(version, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let (request, lines) = tokio::join!(session.next_request(), peer.finish());
        println!("{request:?}");
        let (status, lines) = lines?;
        assert_eq!(status.success(), version == Version::Draft18);
        let mut names = vec!["TRACK_STATUS", "PUBLISH_NAMESPACE", "SUBSCRIBE_NAMESPACE"];
        if version == Version::Draft18 {
            names.push("FETCH");
        } else {
            assert!(matches!(request, Err(Error::Closed { by_peer: false, .. })));
        }
        for name in names {
            let wanted = format!("others: {name} refused, code 3");
            assert!(lines.contains(&wanted), "{lines:?}");
        }
        Ok(())
    })
    .await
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
