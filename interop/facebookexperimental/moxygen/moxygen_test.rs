//! `moqt` with the programs of moxygen, over plain QUIC or over WebTransport: its relay, its
//! clients and its servers. README.md says how to build them.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use moq_interop::{
    Certificate, IS_WEB_TRANSPORT, Mode, Object, Peer, Receiver, Server, connect, drafts,
    free_port, in_time, programs, publish, test_track, track_name,
};
use moqt::proto::{
    AbsoluteLocation, Event, Extensions, FullTrackName, GroupOrder, LocationFilter, ObjectStatus,
    Properties, PropertyValue, PublishDone, PublishDoneStatusCode, PublishOk, PublishRequest,
    RequestErrorCode, RequestUpdateOk, RequestUpdateParameters, SessionCloseErrorCode, SubscribeOk,
    SubscribeRequest, TrackNamespace, Version, encode_properties, property,
};
use moqt::{Error, MoQSession, Request, SubscriptionHandle};
use rstest::rstest;

/// The best one first.
const BOTH: &[Version] = &[Version::Draft22, Version::Draft18];
const GROUPS: u64 = 3;
const INTERVAL: Duration = Duration::from_millis(20);
/// Of moxygen's date server. It must divide a minute.
const TICK: Duration = Duration::from_millis(50);
const RELAY_PATH: &str = "/moq-relay";
const TEST_PATH: &str = "/test";
/// What `forward` is for a relay when it has no subscribers. At draft 18 it says so in
/// PUBLISH_OK, at draft 22 in a REQUEST_UPDATE that follows.
const FORWARD: bool = false;

fn start(program: &str, versions: &[Version], args: &[&str]) -> Result<Peer> {
    let program = programs("MOXYGEN_BIN", "moxygen").join(program);
    let versions = format!("--versions={}", drafts("", versions));
    let args = args.iter().map(ToString::to_string);
    Peer::start(
        &program,
        args.chain([versions, "--logging=DBG1".to_owned()]),
    )
}

/// A server of moxygen.
struct TheirServer {
    port: u16,
    certificate: Certificate,
    versions: Vec<Version>,
    peer: Peer,
}

impl TheirServer {
    fn start(program: &str, versions: &[Version], args: &[&str]) -> Result<Self> {
        let (port, certificate) = (free_port()?, Certificate::new()?);
        let cert = format!("--cert={}", certificate.cert.display());
        let key = format!("--key={}", certificate.key.display());
        let port_is = format!("--port={port}");
        let mut all = vec![cert.as_str(), &key, &port_is];
        all.extend(args);
        let peer = start(program, versions, &all)?;
        Ok(Self {
            port,
            certificate,
            versions: versions.to_vec(),
            peer,
        })
    }

    fn relay(versions: &[Version]) -> Result<Self> {
        Self::start("moqrelayserver", versions, &[])
    }

    async fn connect(&self, path: &str) -> Result<MoQSession> {
        self.connect_with(path, &self.versions).await
    }

    async fn connect_with(&self, path: &str, versions: &[Version]) -> Result<MoQSession> {
        connect(self.port, path, &self.certificate, versions).await
    }
}

/// For moxygen's test programs.
fn transport_name() -> &'static str {
    if IS_WEB_TRANSPORT { "h3wt" } else { "quic" }
}

/// Without it, a client of moxygen uses WebTransport.
fn without_web_transport(is_web_transport: bool) -> Option<&'static str> {
    (!is_web_transport).then_some("--quic_transport")
}

/// moxygen's client. It prints the objects, and ends with the track.
fn text_client(version: Version, port: u16) -> Result<Peer> {
    text_client_with(&[version], port, IS_WEB_TRANSPORT, &[])
}

fn text_client_with(
    versions: &[Version],
    port: u16,
    is_web_transport: bool,
    more: &[&str],
) -> Result<Peer> {
    let url = format!("--connect_url=https://127.0.0.1:{port}{RELAY_PATH}");
    let mut args = vec![
        url.as_str(),
        "--insecure",
        "--connect_timeout=10000",
        "--track_namespace=moq-date",
        "--track_name=date",
    ];
    args.extend(without_web_transport(is_web_transport));
    args.extend(more);
    start("moqtextclient", versions, &args)
}

fn assert_printed(lines: &[String], sent: &[Object]) {
    let is_object = |line: &&str| line.contains("-o") || line.starts_with("ObjectStatus");
    let received = lines.iter().map(String::as_str).filter(is_object);
    let mut received: Vec<_> = received.map(str::to_owned).collect();
    // Streams overtake each other.
    received.sort_unstable();
    let text = |object: &Object| match object.status {
        ObjectStatus::EndOfGroup => "ObjectStatus=3".to_owned(),
        _ => String::from_utf8_lossy(&object.payload).into_owned(),
    };
    let mut wanted: Vec<_> = sent.iter().map(text).collect();
    wanted.sort_unstable();
    assert_eq!(received, wanted);
}

fn next_object(name: FullTrackName) -> SubscribeRequest {
    let mut request = SubscribeRequest::new(name);
    request.params.filter = Some(LocationFilter::NextObject);
    request
}

/// Until the publisher is there: the relay does not know the track before.
async fn subscribe_when_published(session: &MoQSession) -> Result<SubscriptionHandle> {
    loop {
        match session.subscribe(next_object(track_name())).await {
            Err(Error::Request(error)) => {
                ensure!(
                    error.error_code == RequestErrorCode::DOES_NOT_EXIST,
                    "{error:?}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            result => return Ok(result?),
        }
    }
}

/// The date server leaves out no tick, and each object says which one it is.
fn assert_consecutive(mut objects: Vec<Object>, mode: Mode) {
    objects.sort_by_key(Object::location);
    // The last ones may have overtaken others that are not here yet.
    objects.truncate(objects.len() - 5);
    let ticks_per_minute = 60_000 / TICK.as_millis() as u64;
    for object in &objects {
        let subgroup = match mode {
            Mode::Spg => Some(0),
            Mode::Spo => Some(object.id),
            _ => None,
        };
        assert_eq!(object.subgroup, subgroup, "{object:?}");
        // The first object is the minute, the last one the end of the group.
        if (1..=ticks_per_minute).contains(&object.id) {
            assert_eq!(object.payload, (object.id - 1).to_string(), "{object:?}");
        }
    }
    for pair in objects.windows(2) {
        let [last, next] = pair else { continue };
        let is_next = next.group == last.group && next.id == last.id + 1;
        let is_next_minute = next.group == last.group + 1 && next.id == 0;
        assert!(is_next || is_next_minute, "{last:?}, then {next:?}");
    }
}

#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_from_us_to_us(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let (publisher, subscriber) = (
            relay.connect(RELAY_PATH).await?,
            relay.connect(RELAY_PATH).await?,
        );
        let track = publisher.publish(PublishRequest::new(track_name())).await?;
        let objects = test_track(mode, GROUPS, 0);
        let publish = publish(track, objects.clone(), FORWARD, INTERVAL);
        let subscribe = async {
            let subscription = subscribe_when_published(&subscriber).await?;
            let mut receiver = Receiver::new(subscription);
            let received = receiver.rest().await?;
            let done = receiver.done().context("no PUBLISH_DONE")?;
            assert_eq!(done.status_code, PublishDoneStatusCode::TRACK_ENDED);
            anyhow::Ok(received)
        };
        let (published, received) = tokio::join!(publish, subscribe);
        assert_eq!(published?.sent, objects);
        assert_eq!(received?, objects);
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_from_us_to_moxygen(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let track = publisher.publish(PublishRequest::new(track_name())).await?;
        let objects = test_track(mode, GROUPS, 0);
        let mut client = text_client(version, relay.port)?;
        let published = publish(track, objects.clone(), FORWARD, INTERVAL);
        assert_eq!(published.await?.sent, objects);
        assert_printed(&client.succeed().await?, &objects);
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_from_moxygen_to_us_with_a_pause(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        // Once this works, the relay is ready for the other one too.
        let subscriber = relay.connect(RELAY_PATH).await?;
        let args = [
            format!("--relay_url=https://127.0.0.1:{}{RELAY_PATH}", relay.port),
            format!("--port={}", free_port()?),
            format!("--mode={}", mode.name()),
            format!("--interval_ms={}", TICK.as_millis()),
        ];
        let mut args: Vec<_> = args.iter().map(String::as_str).collect();
        args.extend(["--publish", "--insecure"]);
        args.extend(without_web_transport(IS_WEB_TRANSPORT));
        let _publisher = start("moqdateserver", &[version], &args)?;
        let subscription = subscribe_when_published(&subscriber).await?;
        let mut receiver = Receiver::new(subscription);
        assert_consecutive(receiver.take(20).await?, mode);

        let mut params = RequestUpdateParameters::default();
        params.forward = Some(false);
        receiver.subscription().request_update(params).await?;
        // What was under way still comes, but no more than that.
        let late = tokio::time::timeout(TICK * 12, receiver.take(4)).await;
        assert!(late.is_err(), "{late:?} while paused");

        let mut params = RequestUpdateParameters::default();
        params.forward = Some(true);
        receiver.subscription().request_update(params).await?;
        assert_consecutive(receiver.take(20).await?, mode);
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_subscribes(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut client = text_client(version, server.port()?)?;
        let session = server.accept().await?;
        let request = session.next_request().await?;
        let Some(Request::Subscribe(request)) = request else {
            anyhow::bail!("not a SUBSCRIBE: {request:?}");
        };
        ensure!(request.full_track_name == track_name());
        let track = request.accept(SubscribeOk::default())?;
        let objects = test_track(mode, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        assert_printed(&client.succeed().await?, &objects);
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_refuses_an_unknown_track(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let session = relay.connect(RELAY_PATH).await?;
        // Only the request fails: the session can ask again.
        for _ in 0..2 {
            let result = session.subscribe(next_object(track_name())).await;
            let Err(Error::Request(error)) = result else {
                anyhow::bail!("not refused: {result:?}");
            };
            assert_eq!(error.error_code, RequestErrorCode::DOES_NOT_EXIST);
        }
        Ok(())
    })
    .await
}

/// Between the objects of a test track.
const TEST_INTERVAL: Duration = Duration::from_millis(5);
/// Only a field of the name: `last_object` counts.
const OBJECTS_PER_GROUP: u64 = 10;
/// Of a test track.
const TRACK_PRIORITY: u8 = 200;
/// Of a track that does not say it.
const DEFAULT_PRIORITY: u8 = 128;

/// A track of moxygen's test server: its namespace says what is in it.
/// `moxygen/moqtest/CONFORMANCE_README.md` has the fields.
#[derive(Debug, Clone, Copy)]
struct TestTrack {
    /// Stream per group, per object, two streams per group, datagrams.
    preference: u64,
    first_object: u64,
    last_group: u64,
    last_object: u64,
    size_of_first: usize,
    size_of_others: usize,
    group_increment: u64,
    object_increment: u64,
    ends_groups: bool,
    /// The numbers of an integer and of a variable extension, -1: none.
    extensions: (i64, i64),
}

impl TestTrack {
    fn name(&self) -> FullTrackName {
        let numbers = [
            self.preference,
            0,
            self.first_object,
            self.last_group,
            self.last_object,
            OBJECTS_PER_GROUP,
            self.size_of_first as u64,
            self.size_of_others as u64,
            TEST_INTERVAL.as_millis() as u64,
            self.group_increment,
            self.object_increment,
            self.ends_groups.into(),
        ];
        let (integer, variable) = self.extensions;
        let fields = ["moq-test-00".to_owned()].into_iter();
        let fields = fields.chain(numbers.map(|number| number.to_string()));
        let fields = fields.chain([integer.to_string(), variable.to_string(), "0".to_owned()]);
        FullTrackName::new(TrackNamespace::new(fields), "test")
    }

    /// Of 256 bytes, the first one counts the blocks, and the others are "t".
    fn payload(size: usize) -> Vec<u8> {
        let byte = |at: usize| if at % 256 == 0 { (at >> 8) as u8 } else { b't' };
        (0..size).map(byte).collect()
    }

    fn objects(&self) -> Vec<Object> {
        let groups = (0..=self.last_group).step_by(self.group_increment as usize);
        let ids = (self.first_object..=self.last_object).step_by(self.object_increment as usize);
        let last = ids.clone().last();
        let locations = groups.flat_map(|group| ids.clone().map(move |id| (group, id)));
        // A group with an odd number has another priority than the track.
        let priority = |group| (group % 2 == 1).then_some(TRACK_PRIORITY + 1);
        let object = |(group, id)| {
            let subgroup = match self.preference {
                0 => Some(0),
                1 => Some(id),
                2 => Some(id % 2),
                _ => None,
            };
            if self.ends_groups && Some(id) == last {
                let status = ObjectStatus::EndOfGroup;
                let mut end = Object::new(group, id, subgroup, status, Vec::new().into());
                end.priority = priority(group);
                return end;
            }
            let size = if id == self.first_object {
                self.size_of_first
            } else {
                self.size_of_others
            };
            let payload = Self::payload(size).into();
            let mut object = Object::new(group, id, subgroup, ObjectStatus::Normal, payload);
            object.priority = priority(group);
            object.extensions = self.properties(id);
            object
        };
        locations.map(object).collect()
    }

    /// Of an object. moxygen's values are random.
    fn properties(&self, id: u64) -> Extensions {
        let number = |property: i64| u64::try_from(property).ok();
        let (integer, variable) = self.extensions;
        let integer = number(integer).map(|n| (2 * n, PropertyValue::Integer(1_000_000 + id)));
        let bytes = vec![b'p'; 1 + id as usize];
        let variable = number(variable).map(|n| (2 * n + 1, PropertyValue::Bytes(bytes.into())));
        encode_properties(integer.into_iter().chain(variable)).expect("valid properties")
    }

    /// Of the track.
    fn track_properties() -> Extensions {
        let priority = PropertyValue::Integer(TRACK_PRIORITY.into());
        encode_properties([(property::DEFAULT_PUBLISHER_PRIORITY, priority)])
            .expect("a valid property")
    }

    /// For moxygen's test client.
    fn arguments(&self) -> Vec<String> {
        let (integer, variable) = self.extensions;
        vec![
            format!("--forwarding_preference={}", self.preference),
            format!("--start_object={}", self.first_object),
            format!("--last_group={}", self.last_group),
            format!("--last_object_in_track={}", self.last_object),
            format!("--objects_per_group={OBJECTS_PER_GROUP}"),
            format!("--size_of_object_zero={}", self.size_of_first),
            format!("--size_of_object_greater_than_zero={}", self.size_of_others),
            format!("--object_frequency={}", TEST_INTERVAL.as_millis()),
            format!("--group_increment={}", self.group_increment),
            format!("--object_increment={}", self.object_increment),
            format!("--send_end_of_group_markers={}", self.ends_groups),
            format!("--test_integer_extension={integer}"),
            format!("--test_variable_extension={variable}"),
        ]
    }
}

const STREAM_PER_GROUP: TestTrack = TestTrack {
    preference: 0,
    first_object: 0,
    last_group: 4,
    last_object: 9,
    size_of_first: 200_000,
    size_of_others: 100_000,
    group_increment: 1,
    object_increment: 1,
    ends_groups: false,
    extensions: (-1, -1),
};
const STREAM_PER_OBJECT: TestTrack = TestTrack {
    preference: 1,
    size_of_first: 50_000,
    size_of_others: 20_000,
    extensions: (1, 1),
    ..STREAM_PER_GROUP
};
const TWO_STREAMS_AND_GAPS: TestTrack = TestTrack {
    preference: 2,
    size_of_first: 50_000,
    size_of_others: 20_000,
    group_increment: 2,
    object_increment: 3,
    extensions: (-1, 3),
    ..STREAM_PER_GROUP
};
const DATAGRAMS: TestTrack = TestTrack {
    preference: 3,
    size_of_first: 1000,
    size_of_others: 500,
    extensions: (1, 1),
    ..STREAM_PER_GROUP
};
const ENDS_OF_GROUPS: TestTrack = TestTrack {
    first_object: 3,
    last_group: 6,
    last_object: 10,
    size_of_first: 1024,
    size_of_others: 100,
    ends_groups: true,
    extensions: (2, -1),
    ..STREAM_PER_GROUP
};

/// The types of the properties. moxygen's test server chooses the values.
fn types(extensions: &Extensions) -> Vec<u64> {
    let mut properties = Properties::new(extensions.clone());
    let next = || properties.next().map(|property| property.expect("valid").0);
    std::iter::from_fn(next).collect()
}

/// Whoever forwards an object may write its priority, even if it is that of the track.
fn assert_same(received: &[Object], wanted: &[Object], track_priority: u8) {
    let but_payload = |objects: &[Object]| -> Vec<_> {
        let fields = |object: &Object| {
            let (location, subgroup) = (object.location(), object.subgroup);
            let priority = object.priority.unwrap_or(track_priority);
            (location, subgroup, object.status, priority)
        };
        objects.iter().map(fields).collect()
    };
    assert_eq!(but_payload(received), but_payload(wanted));
    let is_same = |(one, other): (&Object, &Object)| one.payload == other.payload;
    assert!(received.iter().zip(wanted).all(is_same), "other payloads");
}

/// Every kind of track.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn test_server(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let server = TheirServer::start("moqtest_server", &[version], &[])?;
        let session = server.connect(TEST_PATH).await?;
        let subscription = session.subscribe(next_object(track.name())).await?;
        let ok = subscription.subscribe_ok().context("no SUBSCRIBE_OK")?;
        assert_eq!(ok.extensions, TestTrack::track_properties());
        let received = Receiver::new(subscription).rest().await?;
        let wanted = track.objects();
        assert_same(&received, &wanted, TRACK_PRIORITY);
        for (received, wanted) in received.iter().zip(&wanted) {
            assert_eq!(types(&received.extensions), types(&wanted.extensions));
        }
        Ok(())
    })
    .await
}

/// moxygen's test client looks at every object that we publish, and at the headers of
/// the streams.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn test_client(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut args = track.arguments();
        args.push(format!(
            "--url=https://127.0.0.1:{}{TEST_PATH}",
            server.port()?
        ));
        args.push(format!("--transport={}", transport_name()));
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut client = start("moqtest_client", &[version], &args)?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        assert_eq!(request.full_track_name, track.name());
        let mut ok = SubscribeOk::default();
        ok.extensions = TestTrack::track_properties();
        publish(request.accept(ok)?, track.objects(), true, TEST_INTERVAL).await?;
        client.succeed().await?;
        assert!(client.has_logged("verification result: SUCCESS"));
        assert!(!client.has_logged("verification result: FAILURE"));
        Ok(())
    })
    .await
}

/// moxygen connects to us, and offers a track.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_publishes(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let name = track.name();
        let fields = name.track_namespace.0.iter();
        let fields: Vec<_> = fields.map(|field| String::from_utf8_lossy(field)).collect();
        let args = [
            format!("--url=https://127.0.0.1:{}{RELAY_PATH}", server.port()?),
            format!("--transport={}", transport_name()),
            format!("--track={}", fields.join("/")),
            "--connect_timeout=10000".to_owned(),
        ];
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut publisher = start("moqtest_publisher", &[version], &args)?;
        let session = server.accept().await?;
        let Some(Request::Publish(request)) = session.next_request().await? else {
            anyhow::bail!("not a PUBLISH");
        };
        assert_eq!(request.full_track_name, name);
        // The track is paused until somebody wants it.
        assert_eq!(request.params.forward, Some(false));
        let mut ok = PublishOk::default();
        ok.params.forward = Some(true);
        let subscription = request.accept(ok)?;
        let received = Receiver::new(subscription).rest().await?;
        assert_same(&received, &track.objects(), TRACK_PRIORITY);
        publisher.succeed().await?;
        Ok(())
    })
    .await
}

/// The relay takes a track at one draft and serves it at another one. Nothing of an object
/// may change.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_keeps_the_objects(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Version::Draft18, Version::Draft22)] to: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[Version::Draft22, Version::Draft18])?;
        let publisher = relay.connect_with(RELAY_PATH, &[from]).await?;
        let subscriber = relay.connect_with(RELAY_PATH, &[to]).await?;
        let mut request = PublishRequest::new(track_name());
        request.extensions = TestTrack::track_properties();
        let published = publisher.publish(request).await?;
        let objects = track.objects();
        let publish = publish(published, objects.clone(), FORWARD, TEST_INTERVAL);
        let subscribe = async {
            let subscription = subscribe_when_published(&subscriber).await?;
            let ok = subscription.subscribe_ok().context("no SUBSCRIBE_OK")?;
            assert_eq!(ok.extensions, TestTrack::track_properties());
            anyhow::Ok(Receiver::new(subscription).rest().await?)
        };
        let (published, received) = tokio::join!(publish, subscribe);
        published?;
        let received = received?;
        assert_same(&received, &objects, TRACK_PRIORITY);
        for (received, wanted) in received.iter().zip(&objects) {
            assert_eq!(received.extensions, wanted.extensions);
        }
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
#[ignore = "needs moxygen"]
async fn the_version_is_negotiated(
    #[case] ours: &[Version],
    #[case] theirs: &[Version],
    #[case] chosen: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(theirs)?;
        let publisher = relay.connect_with(RELAY_PATH, ours).await?;
        assert_eq!(publisher.version(), chosen);
        // With us as the server.
        let server = Server::new(ours)?;
        let mut client = text_client_with(theirs, server.port()?, IS_WEB_TRANSPORT, &[])?;
        let session = server.accept().await?;
        assert_eq!(session.version(), chosen);
        // Both sides mean the same version, or this would not work.
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        let track = request.accept(SubscribeOk::default())?;
        let objects = test_track(Mode::Spg, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        assert_printed(&client.succeed().await?, &objects);
        Ok(())
    })
    .await
}

#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn no_common_version_is_no_session(
    #[values(true, false)] we_have_the_new_one: bool,
) -> Result<()> {
    let (old, new) = (Version::Draft18, Version::Draft22);
    let (ours, theirs) = if we_have_the_new_one {
        (new, old)
    } else {
        (old, new)
    };
    in_time(async {
        let relay = TheirServer::relay(&[theirs])?;
        // The relay is there: this one works.
        relay.connect(RELAY_PATH).await?;
        let result = relay.connect_with(RELAY_PATH, &[ours]).await;
        assert!(result.is_err(), "{result:?}");

        let server = Server::new(&[ours])?;
        let mut client = text_client(theirs, server.port()?)?;
        let accept = tokio::time::timeout(Duration::from_secs(3), server.accept());
        let ended = client.finish();
        let (accepted, _) = tokio::join!(accept, ended);
        assert!(!matches!(accepted, Ok(Ok(_))), "{accepted:?}");
        Ok(())
    })
    .await
}

/// Four subscribers of one track, two of them at each draft, two of them of moxygen.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_with_many_subscribers(
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(BOTH)?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let request = PublishRequest::new(track_name());
        let mut track = publisher.publish(request).await?;
        let mut subscriptions = Vec::new();
        let mut clients = Vec::new();
        let subscribe = async {
            for version in [Version::Draft18, Version::Draft22] {
                let session = relay.connect_with(RELAY_PATH, &[version]).await?;
                let subscription = subscribe_when_published(&session).await?;
                subscriptions.push((session, Receiver::new(subscription)));
                let mut client = text_client(version, relay.port)?;
                client.wait_for("requestID=").await?;
                clients.push(client);
            }
            anyhow::Ok(())
        };
        // Until all of them are there, the publisher has nothing.
        let answer = async {
            while let Some(update) = track.next_update().await? {
                update.accept(RequestUpdateOk::default())?;
            }
            anyhow::Ok(())
        };
        tokio::select! {
            result = subscribe => result?,
            result = answer => anyhow::bail!("the relay does not want it: {result:?}"),
        }
        let objects = test_track(mode, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        for (_session, receiver) in &mut subscriptions {
            assert_eq!(receiver.rest().await?, objects);
        }
        for client in &mut clients {
            assert_printed(&client.succeed().await?, &objects);
        }
        Ok(())
    })
    .await
}

/// Two tracks of one session, and a subscriber that leaves and comes back.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_with_two_tracks(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let subscriber = relay.connect(RELAY_PATH).await?;
        let other = FullTrackName::new(TrackNamespace::new(["moq-date"]), "other");
        let one = publisher.publish(PublishRequest::new(track_name())).await?;
        let two = publisher
            .publish(PublishRequest::new(other.clone()))
            .await?;
        let objects = test_track(Mode::Spg, 30, 0);
        let datagrams = test_track(Mode::Datagram, GROUPS, 0);
        let publish_one = publish(one, objects.clone(), FORWARD, INTERVAL);
        let publish_two = publish(two, datagrams.clone(), FORWARD, INTERVAL);
        let subscribe = async {
            let mut first = Receiver::new(subscribe_when_published(&subscriber).await?);
            let begin = first.take(4).await?;
            assert_eq!(begin, objects[..4]);
            let second = subscriber.subscribe(next_object(other)).await?;
            drop(first);
            let second = Receiver::new(second).rest().await?;
            let again = subscribe_when_published(&subscriber).await?;
            let again = Receiver::new(again).rest().await?;
            anyhow::Ok((second, again))
        };
        let (one, two, received) = tokio::join!(publish_one, publish_two, subscribe);
        one?;
        two?;
        let (second, again) = received?;
        assert_same(&second, &datagrams, DEFAULT_PRIORITY);
        assert!(!again.is_empty() && objects.ends_with(&again), "{again:?}");
        Ok(())
    })
    .await
}

/// The subscriber comes first, and the relay holds its request.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_waits_for_a_publisher(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let subscriber = relay.connect(RELAY_PATH).await?;
        let mut request = next_object(track_name());
        request.params.rendezvous_timeout = Some(Duration::from_millis(200));
        let begin = Instant::now();
        let result = subscriber.subscribe(request.clone()).await;
        assert!(matches!(result, Err(Error::Request(_))), "{result:?}");
        assert!(begin.elapsed() >= Duration::from_millis(200));

        request.params.rendezvous_timeout = Some(Duration::from_secs(20));
        let objects = test_track(Mode::Spg, GROUPS, 0);
        let publish = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let track = publisher.publish(PublishRequest::new(track_name())).await?;
            publish(track, objects.clone(), FORWARD, INTERVAL).await
        };
        let subscribe = async {
            let subscription = subscriber.subscribe(request).await?;
            Receiver::new(subscription).rest().await
        };
        let (published, received) = tokio::join!(publish, subscribe);
        published?;
        assert_eq!(received?, objects);
        Ok(())
    })
    .await
}

/// The relay says GOAWAY. Then there are no new requests, but the track goes on.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_goes_away(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let subscriber = relay.connect(RELAY_PATH).await?;
        let track = publisher.publish(PublishRequest::new(track_name())).await?;
        let objects = test_track(Mode::Spg, 6, 0);
        let publish = publish(track, objects.clone(), FORWARD, INTERVAL);
        let subscribe = async {
            let mut receiver = Receiver::new(subscribe_when_published(&subscriber).await?);
            let mut received = receiver.take(3).await?;
            relay.peer.signal("USR1").await?;
            for session in [&subscriber, &publisher] {
                let event = session.next_event().await?;
                assert!(matches!(event, Some(Event::Goaway(_))), "{event:?}");
            }
            let result = subscriber.subscribe(next_object(track_name())).await;
            assert!(matches!(result, Err(Error::Api(_))), "{result:?}");
            received.extend(receiver.rest().await?);
            anyhow::Ok(received)
        };
        let (published, received) = tokio::join!(publish, subscribe);
        published?;
        assert_eq!(received?, objects);
        Ok(())
    })
    .await
}

/// What moxygen's client wants arrives as it was meant.
#[rstest]
#[case(&[], LocationFilter::NextObject)]
#[case(&["--sg=2", "--so=3"], LocationFilter::AbsoluteStart(AbsoluteLocation::new(2, 3)))]
#[case(
    &["--sg=2", "--so=3", "--eg=4"],
    LocationFilter::AbsoluteStartGroupEnd { start: AbsoluteLocation::new(2, 3), end_group: 4 }
)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn parameters_of_moxygen(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] filter_args: &[&str],
    #[case] filter: LocationFilter,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut args = vec![
            "--auth_token=secret",
            "--delivery_timeout=700",
            "--rendezvous_timeout=900",
            "--forward=false",
        ];
        args.extend(filter_args);
        let port = server.port()?;
        let mut client = text_client_with(&[version], port, IS_WEB_TRANSPORT, &args)?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        let params = &request.params;
        println!("{params:?}");
        // `--eg` is a whole group at 18. At 22 it is the first object of that group.
        let filter = match filter {
            LocationFilter::AbsoluteStartGroupEnd { start, end_group }
                if version == Version::Draft22 =>
            {
                let end = AbsoluteLocation::new(end_group, 0);
                LocationFilter::AbsoluteRange { start, end }
            }
            filter => filter,
        };
        assert_eq!(params.filter, Some(filter));
        assert_eq!(params.forward, Some(false));
        assert_eq!(params.group_order, Some(GroupOrder::OldestFirst));
        let timeouts = (params.object_delivery_timeout, params.rendezvous_timeout);
        let wanted = (Duration::from_millis(700), Duration::from_millis(900));
        assert_eq!(timeouts, (Some(wanted.0), Some(wanted.1)));
        assert_eq!(params.auth_tokens.len(), 1);
        assert!(format!("{:?}", params.auth_tokens).contains("secret"));
        let track = request.accept(SubscribeOk::default())?;
        track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))?;
        client.succeed().await?;
        Ok(())
    })
    .await
}

/// We have no FETCH yet. moxygen's client asks for one if it wants objects of the past. That
/// fails, and the rest of the session does not notice.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn fetch_is_refused(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let port = server.port()?;
        let args = ["--sg=0", "--so=0"];
        let mut client = text_client_with(&[version], port, IS_WEB_TRANSPORT, &args)?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        let mut ok = SubscribeOk::default();
        ok.largest = Some(AbsoluteLocation::new(0, 1));
        let track = request.accept(ok)?;
        let objects = test_track(Mode::Spg, GROUPS, 0).split_off(2);
        let publish = publish(track, objects.clone(), true, INTERVAL);
        // It is refused while nobody waits for it, too.
        let requests = session.next_request();
        tokio::select! {
            result = publish => assert_eq!(result?.sent, objects),
            request = requests => anyhow::bail!("a request: {request:?}"),
        }
        assert_printed(&client.succeed().await?, &objects);
        assert!(client.has_logged("Fetch failed err=3"));
        Ok(())
    })
    .await
}

/// Nor fills, which are new in draft 22. The whole SUBSCRIBE is refused then.
#[tokio::test]
#[ignore = "needs moxygen"]
async fn fill_is_refused() -> Result<()> {
    in_time(async {
        let version = Version::Draft22;
        let server = Server::new(&[version])?;
        let port = server.port()?;
        let mut client = text_client_with(&[version], port, IS_WEB_TRANSPORT, &["--fill"])?;
        let session = server.accept().await?;
        // The client ends the session, but not itself: it goes on waiting for the fill.
        let refused = client.wait_for("SubscribeError id=0 code=3");
        let (request, refused) = tokio::join!(session.next_request(), refused);
        refused?;
        // Over WebTransport, moxygen gives up the control streams a moment before it closes the
        // session. That is a violation, and we may be the first to say so.
        let violation = SessionCloseErrorCode::PROTOCOL_VIOLATION;
        match request {
            Ok(None) => {}
            Err(Error::Closed { code, .. }) if IS_WEB_TRANSPORT && code == violation => {}
            request => anyhow::bail!("{request:?}"),
        }
        Ok(())
    })
    .await
}

/// moxygen's client uses the transport that we do not have at the other end of the relay,
/// or, over WebTransport, connects to our server with native QUIC.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn between_transports(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let track = publisher.publish(PublishRequest::new(track_name())).await?;
        let objects = test_track(Mode::Spg, GROUPS, 0);
        let mut client = text_client_with(&[version], relay.port, !IS_WEB_TRANSPORT, &[])?;
        publish(track, objects.clone(), FORWARD, INTERVAL).await?;
        assert_printed(&client.succeed().await?, &objects);

        if IS_WEB_TRANSPORT {
            let server = Server::new(&[version])?;
            for is_web_transport in [true, false] {
                let port = server.port()?;
                let mut client = text_client_with(&[version], port, is_web_transport, &[])?;
                let session = server.accept().await?;
                let Some(Request::Subscribe(request)) = session.next_request().await? else {
                    anyhow::bail!("not a SUBSCRIBE");
                };
                let track = request.accept(SubscribeOk::default())?;
                publish(track, objects.clone(), true, INTERVAL).await?;
                assert_printed(&client.succeed().await?, &objects);
            }
        }
        Ok(())
    })
    .await
}
