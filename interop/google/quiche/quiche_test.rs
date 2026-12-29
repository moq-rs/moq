//! `moqt` with the MoQT session of Google's QUICHE, over plain QUIC. The peer is
//! `raw_moqt`: README.md says how to build it.
//!
//! QUICHE writes one format under both names, draft 22 but for some of FETCH. At draft 18
//! a Location Filter looks different, so there the tests do without.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use moq_interop::{
    Certificate, Mode, Object, Peer, Receiver, Server, connect, draft, free_port, in_time,
    programs, publish, test_track, track_name,
};
use moqt::proto::{
    FullTrackName, LocationFilter, PublishOk, PublishRequest, RequestError, RequestErrorCode,
    RequestUpdateParameters, SubscribeOk, SubscribeRequest, TrackNamespace, Version,
};
use moqt::{Error, MoQSession, Request, TrackPublisher};
use rstest::rstest;

const GROUPS: u64 = 3;
/// As `raw_moqt` does it.
const INTERVAL: Duration = Duration::from_millis(60);
/// More than fits into any packet, and into the first flow control windows together.
const BIG: usize = 300_000;

fn start(version: Version, mode: Mode, port: u16, args: &[&str]) -> Result<Peer> {
    let program = programs("QUICHE_BIN", "quiche").join("raw_moqt");
    let all = [
        format!("--versions=moqt-{}", draft(version)),
        format!("--mode={}", mode.name()),
        format!("--port={port}"),
        format!("--filter={}", version == Version::Draft22),
    ];
    let args = args.iter().map(ToString::to_string);
    Peer::start(&program, all.into_iter().chain(args))
}

/// QUICHE as the server.
async fn serve(version: Version, mode: Mode, args: &[&str]) -> Result<(Peer, MoQSession)> {
    let (port, certificate) = (free_port()?, Certificate::new()?);
    let cert = format!("--certificate_file={}", certificate.cert.display());
    let key = format!("--key_file={}", certificate.key.display());
    let mut all = vec!["--role=server", &cert, &key];
    all.extend(args);
    let mut peer = start(version, mode, port, &all)?;
    peer.wait_for("server: listening").await?;
    let session = connect(port, "/live", &certificate, version).await?;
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
        assert!(payloads.contains(&text.as_str()), "no {text}");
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
        let server = Server::new(version)?;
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
        let server = Server::new(version)?;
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
        let server = Server::new(version)?;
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
        let server = Server::new(version)?;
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

        let server = Server::new(version)?;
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
        let server = Server::new(Version::Draft18)?;
        let args = ["--role=client", "--action=subscribe", "--filter=true"];
        let mut peer = start(Version::Draft18, Mode::Spg, server.port()?, &args)?;
        let session = server.accept().await?;
        let result = session.next_request().await;
        println!("{result:?}");
        assert!(matches!(result, Err(Error::Closed { by_peer: false, .. })));
        let (status, _) = peer.finish().await?;
        assert!(!status.success());
        Ok(())
    })
    .await
}
