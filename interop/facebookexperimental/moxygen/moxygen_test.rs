//! `moqt` with the programs of moxygen, over plain QUIC or over WebTransport: its relay, its
//! clients and its servers. README.md says how to build them.

#[path = "../../util/mod.rs"]
mod util;

use std::iter::once;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use moqr::MoQForwarder;
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode, SessionCloseErrorCode};
use moqt::proto::filter::{LocationFilter, RangeFilter, to_fetch_range};
use moqt::proto::message::{
    Fetch, Goaway, PublishDone, PublishNamespace, PublishNamespaceOk, PublishOk, PublishRequest,
    RequestUpdateOk, SubscribeNamespace, SubscribeOk, SubscribeRequest, SubscribeTracks,
    SubscribeTracksOk, TrackStatus,
};
use moqt::proto::object::ObjectStatus;
use moqt::proto::parameter::{
    FetchParameters, FillParameters, GroupOrder, PublishOkParameters, RequestUpdateParameters,
    SubscribeParameters, SubscribeTracksParameters,
};
use moqt::proto::property::{Extensions, Properties, PropertyValue, encode_properties};
use moqt::proto::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqt::proto::{Event, Version, property};
use moqt::{Error, MoQTSession, NamespaceEvent, Request, SubscriptionHandle};
use rstest::rstest;
use tokio::sync::mpsc;

use moqx::chat::{Chat, ChatEvent, Person};
use moqx::forwarder::Forwarder;
use util::{
    Certificate, Filtered, IS_WEB_TRANSPORT, Mode, Namespaces, Object, OpenTrack, Pace, Peer,
    Receiver, RelayServer, Server, connect, connect_with, drafts, ensure_no_filters_go_to,
    fetch_all, fetch_filtered, fetchable, forward, free_port, in_time, little_room, many_streams,
    programs, publish, publish_and_pause, publish_to, serve_fetch, serve_next, subscribe_filtered,
    test_track, track_name, write_range,
};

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

    async fn connect(&self, path: &str) -> Result<MoQTSession> {
        self.connect_with(path, &self.versions).await
    }

    async fn connect_with(&self, path: &str, versions: &[Version]) -> Result<MoQTSession> {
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
    SubscribeRequest::new(name)
        .with_params(SubscribeParameters::default().with_filter(LocationFilter::NextObject))
}

/// Until the publisher is there: the relay does not know the track before.
async fn subscribe_when_published(session: &MoQTSession) -> Result<SubscriptionHandle> {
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

        let params = RequestUpdateParameters::default().with_forward(false);
        receiver.subscription().request_update(params).await?;
        // What was under way still comes, but no more than that.
        let late = tokio::time::timeout(TICK * 12, receiver.take(4)).await;
        assert!(late.is_err(), "{late:?} while paused");

        let params = RequestUpdateParameters::default().with_forward(true);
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
/// For a second subscriber, which has to come before the track ends. Some have only 12 objects.
const SLOW_INTERVAL: Duration = Duration::from_millis(40);
/// For moxygen's test client, which wants the groups in order. Each one has a stream of its own,
/// so a group must have arrived before the next one begins.
const GROUP_BY_GROUP: Pace = Pace {
    interval: TEST_INTERVAL,
    before_group: Duration::from_millis(100),
};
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
    interval: Duration,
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
            self.interval.as_millis() as u64,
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
            format!("--object_frequency={}", self.interval.as_millis()),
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
    interval: TEST_INTERVAL,
    group_increment: 1,
    object_increment: 1,
    ends_groups: false,
    extensions: (-1, -1),
};
/// Even groups are more important than odd ones. If the line is busy, a relay sends them first, but
/// moxygen's client wants the groups in order.
const SMALL_STREAM_PER_GROUP: TestTrack = TestTrack {
    size_of_first: 2000,
    size_of_others: 1000,
    ..STREAM_PER_GROUP
};
/// Enough that a FETCH has to wait for its reader. moxygen's client does not wait for ever.
const MEDIUM_STREAM_PER_GROUP: TestTrack = TestTrack {
    size_of_first: 40_000,
    size_of_others: 20_000,
    ..STREAM_PER_GROUP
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

fn test_client_for(
    track: &TestTrack,
    version: Version,
    port: u16,
    more: Vec<String>,
) -> Result<Peer> {
    let mut args = track.arguments();
    args.push(format!("--url=https://127.0.0.1:{port}{TEST_PATH}"));
    args.push(format!("--transport={}", transport_name()));
    args.extend(more);
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    start("moqtest_client", &[version], &args)
}

async fn assert_success(test_client: &mut Peer) -> Result<()> {
    test_client.succeed().await?;
    assert!(test_client.has_logged("verification result: SUCCESS"));
    assert!(!test_client.has_logged("verification result: FAILURE"));
    Ok(())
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
        let mut client = test_client_for(&track, version, server.port()?, Vec::new())?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        assert_eq!(request.full_track_name, track.name());
        let ok = SubscribeOk::default().with_extensions(TestTrack::track_properties());
        publish(request.accept(ok)?, track.objects(), true, GROUP_BY_GROUP).await?;
        assert_success(&mut client).await
    })
    .await
}

fn test_publisher(track: &TestTrack, version: Version, port: u16) -> Result<Peer> {
    test_publisher_with(track, version, port, &[])
}

fn test_publisher_with(
    track: &TestTrack,
    version: Version,
    port: u16,
    more: &[&str],
) -> Result<Peer> {
    let name = track.name();
    let fields = name.track_namespace.0.iter();
    let fields: Vec<_> = fields.map(|field| String::from_utf8_lossy(field)).collect();
    let args = [
        format!("--url=https://127.0.0.1:{port}{RELAY_PATH}"),
        format!("--transport={}", transport_name()),
        format!("--track={}", fields.join("/")),
        "--connect_timeout=10000".to_owned(),
    ];
    let args: Vec<_> = args
        .iter()
        .map(String::as_str)
        .chain(more.iter().copied())
        .collect();
    start("moqtest_publisher", &[version], &args)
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
        let mut publisher = test_publisher(&track, version, server.port()?)?;
        let session = server.accept().await?;
        let Some(Request::Publish(request)) = session.next_request().await? else {
            anyhow::bail!("not a PUBLISH");
        };
        assert_eq!(request.full_track_name, name);
        // The track is paused until somebody wants it.
        assert_eq!(request.params.forward, Some(false));
        let ok =
            PublishOk::default().with_params(PublishOkParameters::default().with_forward(true));
        let subscription = request.accept(ok)?;
        let received = Receiver::new(subscription).rest().await?;
        assert_same(&received, &track.objects(), TRACK_PRIORITY);
        publisher.succeed().await?;
        Ok(())
    })
    .await
}

/// The same, but we read nothing before moxygen has closed the session and has gone. It waits until we
/// have acknowledged everything, so all of it has to be there. Our session stops reading at 256 KiB.
#[rstest]
#[case::stream_per_group(MEDIUM_STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_has_gone_before_we_read(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut publisher = test_publisher(&track, version, server.port()?)?;
        let session = server.accept().await?;
        let Some(Request::Publish(request)) = session.next_request().await? else {
            anyhow::bail!("not a PUBLISH");
        };
        let ok =
            PublishOk::default().with_params(PublishOkParameters::default().with_forward(true));
        let subscription = request.accept(ok)?;
        publisher.succeed().await?;
        let received = Receiver::new(subscription).rest().await?;
        assert_same(&received, &track.objects(), TRACK_PRIORITY);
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
        let request =
            PublishRequest::new(track_name()).with_extensions(TestTrack::track_properties());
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
        let mut track = OpenTrack::from(publisher.publish(request).await?);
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
            while let Some(update) = track.updates.next().await? {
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

/// The relay may open 1,024 streams to us. One track needs more, and nobody reads it. The other
/// one goes on, because our session gives up old streams.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_with_a_track_that_nobody_reads(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let (port, certificate) = (relay.port, &relay.certificate);
        let versions = [version];
        let subscriber = connect_with(port, RELAY_PATH, certificate, &versions, little_room());
        let subscriber = subscriber.await?;
        let other = FullTrackName::new(TrackNamespace::new(["moq-date"]), "other");
        let one = publisher.publish(PublishRequest::new(track_name())).await?;
        let two = publisher
            .publish(PublishRequest::new(other.clone()))
            .await?;
        let objects = many_streams(1500);
        let interval = Duration::from_millis(5);
        let publish_one = publish_and_pause(one, objects.clone(), FORWARD, interval);
        let publish_two = publish_and_pause(two, objects.clone(), FORWARD, interval);
        let subscribe = async {
            let unread = subscribe_when_published(&subscriber).await?;
            let read = subscriber.subscribe(next_object(other)).await?;
            let read = Receiver::new(read).rest().await?;
            let unread = Receiver::new(unread).rest().await?;
            anyhow::Ok((read, unread))
        };
        let (one, two, received) = tokio::join!(publish_one, publish_two, subscribe);
        one?;
        two?;
        let (read, unread) = received?;
        assert!(read.len() > 1200, "{}", read.len());
        let first = objects.len() - read.len();
        assert_same(&read, &objects[first..], DEFAULT_PRIORITY);
        // As much as we have room for, and what the relay sent at the end.
        assert!((50..1000).contains(&unread.len()), "{}", unread.len());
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
        let publish = publish_and_pause(track, objects.clone(), FORWARD, INTERVAL);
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

// ---------------------------------------------------------------------------
// The past: FETCH, fills and TRACK_STATUS

fn fetch_request(name: FullTrackName, filter: LocationFilter) -> Fetch {
    Fetch::new(name).with_params(FetchParameters::default().with_filter(filter))
}

/// Each object once: a fill for what was there before, and then the live track.
fn from_the_beginning(name: FullTrackName) -> SubscribeRequest {
    let fill = FillParameters::default().with_filter(LocationFilter::None);
    let mut request = next_object(name);
    request.params.fill = Some(fill);
    request
}

/// A FETCH says the priority of each object, but moxygen's cache does not keep it.
fn assert_fetched(received: &[Object], wanted: &[Object]) {
    let plain = |objects: &[Object]| -> Vec<Object> {
        let plain = |object: &Object| {
            let mut object = object.clone();
            object.priority = None;
            object
        };
        objects.iter().map(plain).collect()
    };
    let (mut received, mut wanted) = (plain(received), plain(wanted));
    for objects in [&mut received, &mut wanted] {
        for object in objects {
            // moxygen's test server chooses the values.
            object.extensions = Extensions::new();
        }
    }
    let locations =
        |objects: &[Object]| -> Vec<_> { objects.iter().map(Object::location).collect() };
    assert_eq!(locations(&received), locations(&wanted));
    for (received, wanted) in received.iter().zip(&wanted) {
        assert_eq!(received, wanted);
    }
}

const RANGE: (AbsoluteLocation, AbsoluteLocation) =
    (AbsoluteLocation::new(1, 2), AbsoluteLocation::new(3, 4));

/// Of the objects that a FETCH can have, those from `RANGE`.
fn in_range(objects: &[Object]) -> Vec<Object> {
    let mut objects = fetchable(objects);
    objects.retain(|object| RANGE.0 <= object.location() && object.location() <= RANGE.1);
    objects
}

/// moxygen's test server has the whole track at once for a FETCH.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn we_fetch(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let server = TheirServer::start("moqtest_server", &[version], &[])?;
        let session = server.connect(TEST_PATH).await?;
        let objects = track.objects();
        let last = objects.last().context("no objects")?.location();
        let (start, end) = (AbsoluteLocation::new(0, 0), last.group);
        let whole = LocationFilter::AbsoluteStartGroupEnd {
            start,
            end_group: end,
        };
        let mut fetch = session.fetch(fetch_request(track.name(), whole))?;
        assert_fetched(&fetch_all(&mut fetch).await?, &fetchable(&objects));
        let ok = fetch.fetch_ok().await?;
        assert_eq!((ok.end_location, ok.end_of_track), (last, true));

        let (start, end) = RANGE;
        let range = LocationFilter::AbsoluteRange { start, end };
        let mut fetch = session.fetch(fetch_request(track.name(), range))?;
        assert_fetched(&fetch_all(&mut fetch).await?, &in_range(&objects));
        let ok = fetch.fetch_ok().await?;
        assert_eq!((ok.end_location, ok.end_of_track), (end, false));

        // moxygen can only go forwards. That is a REQUEST_ERROR.
        let mut backwards = fetch_request(track.name(), whole);
        backwards.params.group_order = Some(GroupOrder::NewestFirst);
        let result = session.fetch(backwards)?.next().await;
        let Err(Error::Request(error)) = result else {
            anyhow::bail!("{result:?}");
        };
        assert_eq!(error.error_code, RequestErrorCode::NOT_SUPPORTED);
        // The session goes on after a FETCH that we give up.
        drop(session.fetch(fetch_request(track.name(), whole))?);
        let mut fetch = session.fetch(fetch_request(track.name(), whole))?;
        assert_eq!(
            fetch_all(&mut fetch).await?.len(),
            fetchable(&objects).len()
        );
        Ok(())
    })
    .await
}

/// moxygen's test client checks our FETCH_OK and each object. The last range goes beyond the
/// track. If one ends with a whole group in the middle, moxygen wants to see the next group in
/// FETCH_OK; by the drafts it is the End Location of the request.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_fetches(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
    #[values(None, Some("3,5"), Some("9,0"))] end: Option<&str>,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut args = vec!["--request=fetch".to_owned()];
        if let Some(end) = end {
            args.push("--start_location=1,2".to_owned());
            args.push(format!("--end_location={end}"));
        }
        let mut client = test_client_for(&track, version, server.port()?, args)?;
        let session = server.accept().await?;
        let Some(Request::Fetch(request)) = session.next_request().await? else {
            anyhow::bail!("not a FETCH");
        };
        assert_eq!(request.full_track_name, track.name());
        let extensions = TestTrack::track_properties();
        serve_fetch(request, &track.objects(), extensions, Duration::ZERO).await?;
        assert_success(&mut client).await
    })
    .await
}

/// moxygen's test client joins a track in the middle, with a fill. At draft 18 that is a
/// joining FETCH.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_joins(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
    #[values("0", "2", "-1")] join_start: &str,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let args = vec![format!("--join_start={join_start}")];
        let mut client = test_client_for(&track, version, server.port()?, args)?;
        let session = server.accept().await?;
        let objects = track.objects();
        let middle = objects.len() / 2 + 1;
        let extensions = TestTrack::track_properties();
        publish_from_the_middle(&session, &objects, middle, extensions, Duration::ZERO).await?;
        assert_success(&mut client).await
    })
    .await
}

/// Answers a SUBSCRIBE when the first `middle` objects are there. The others follow. The fill
/// is a part of the subscription, or a FETCH behind it.
async fn publish_from_the_middle(
    session: &MoQTSession,
    objects: &[Object],
    middle: usize,
    extensions: Extensions,
    before_end: Duration,
) -> Result<()> {
    let (past, live) = objects.split_at(middle);
    let Some(Request::Subscribe(request)) = session.next_request().await? else {
        anyhow::bail!("not a SUBSCRIBE");
    };
    assert_eq!(request.params.filter, Some(LocationFilter::NextObject));
    let mut ok = SubscribeOk::default();
    ok.largest = past.last().map(Object::location);
    ok.extensions = extensions.clone();
    let largest = ok.largest;
    let fill = request.params.fill.clone();
    assert_eq!(fill.is_some(), session.version() == Version::Draft22);
    let mut track = request.accept(ok)?;
    let past = async {
        if let Some(fill) = fill {
            let filter = fill.filter.context("no filter")?;
            let range = to_fetch_range(filter, largest).context("an empty fill")?;
            let stream = track.begin_fill(None).await?;
            return Ok((track, Some((stream, range))));
        }
        anyhow::Ok((track, None))
    };
    let (track, fill) = past.await?;
    let past = async {
        if let Some((stream, range)) = fill {
            write_range(stream, objects, range, before_end).await?;
            return Ok(());
        }
        let Some(Request::Fetch(request)) = session.next_request().await? else {
            anyhow::bail!("no FETCH joins the subscription");
        };
        let filter = request.params.filter;
        let Some(LocationFilter::AbsoluteRange { end, .. }) = filter else {
            anyhow::bail!("the FETCH was not resolved: {filter:?}");
        };
        assert_eq!(Some(end), largest);
        let until = objects.partition_point(|object| object.location() <= end);
        Ok(serve_fetch(request, &objects[..until], extensions, before_end).await?)
    };
    let live = publish(track, live.to_vec(), true, GROUP_BY_GROUP);
    let (past, live) = tokio::join!(past, live);
    past?;
    assert_eq!(live?.sent, objects[middle..]);
    Ok(())
}

/// moxygen's test server runs a track for its first subscriber. The second one comes late, and
/// a fill has the rest.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn we_join(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    let track = TestTrack {
        interval: SLOW_INTERVAL,
        ..track
    };
    in_time(async {
        let server = TheirServer::start("moqtest_server", &[version], &[])?;
        let first = server.connect(TEST_PATH).await?;
        let second = server.connect(TEST_PATH).await?;
        let status = first.track_status(TrackStatus::new(track.name())).await?;
        assert_eq!(status.largest, None, "nobody has subscribed yet");
        let subscription = first.subscribe(next_object(track.name())).await?;
        let mut receiver = Receiver::new(subscription);
        receiver.take(2).await?;
        let status = second.track_status(TrackStatus::new(track.name())).await?;
        assert!(
            status.largest >= Some(AbsoluteLocation::new(0, 1)),
            "{status:?}"
        );
        assert_eq!(status.track_properties, TestTrack::track_properties());
        let late = async {
            let subscription = second.subscribe(from_the_beginning(track.name())).await?;
            let largest = subscription.subscribe_ok().and_then(|ok| ok.largest);
            let mut receiver = Receiver::new(subscription);
            let received = receiver.rest().await?;
            assert_eq!(receiver.fills(), 1);
            anyhow::Ok((largest, received))
        };
        // Both read at the same time.
        let (first, late) = tokio::join!(receiver.rest(), late);
        first?;
        let (largest, received) = late?;
        assert!(largest >= status.largest);
        assert_fetched(&received, &track.objects());
        let unknown = FullTrackName::new(TrackNamespace::new(["unknown"]), "x");
        let result = second.track_status(TrackStatus::new(unknown)).await;
        assert!(matches!(result, Err(Error::Request(_))), "{result:?}");
        Ok(())
    })
    .await
}

/// Until it is cancelled: the relay may ask the publisher for what it does not have.
async fn answer_fetches(session: &MoQTSession, objects: &[Object]) -> Result<usize> {
    let mut count = 0;
    while let Some(request) = session.next_request().await? {
        let Request::Fetch(request) = request else {
            anyhow::bail!("not a FETCH: {request:?}");
        };
        count += 1;
        let extensions = TestTrack::track_properties();
        serve_fetch(request, objects, extensions, Duration::ZERO).await?;
    }
    Ok(count)
}

/// The relay has one subscriber from the beginning, and another one comes late. That one gets
/// the past from the cache.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_with_a_late_subscriber(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Version::Draft18, Version::Draft22)] to: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(BOTH)?;
        let publisher = relay.connect_with(RELAY_PATH, &[from]).await?;
        let first = relay.connect_with(RELAY_PATH, &[from]).await?;
        let late = relay.connect_with(RELAY_PATH, &[to]).await?;
        let request =
            PublishRequest::new(track_name()).with_extensions(TestTrack::track_properties());
        let published = publisher.publish(request).await?;
        let objects = track.objects();
        let publish = publish_and_pause(published, objects.clone(), FORWARD, TEST_INTERVAL * 4);
        let first = async {
            let mut receiver = Receiver::new(subscribe_when_published(&first).await?);
            let mut received = receiver.take(10).await?;
            let late = async {
                let status = late.track_status(TrackStatus::new(track_name())).await?;
                assert!(status.largest.is_some(), "{status:?}");
                let subscription = late.subscribe(from_the_beginning(track_name())).await?;
                let mut receiver = Receiver::new(subscription);
                let received = receiver.rest().await?;
                assert_eq!(receiver.fills(), 1);
                anyhow::Ok(received)
            };
            let (rest, late) = tokio::join!(receiver.rest(), late);
            received.extend(rest?);
            received.sort_by_key(Object::location);
            anyhow::Ok((received, late?))
        };
        let both = async { tokio::join!(publish, first) };
        let (published, received) = tokio::select! {
            both = both => both,
            result = answer_fetches(&publisher, &objects) => anyhow::bail!("{result:?}"),
        };
        published?;
        let (first, late) = received?;
        assert_fetched(&first, &objects);
        assert_fetched(&late, &objects);
        Ok(())
    })
    .await
}

/// Nobody has subscribed, so the relay has nothing. It sends the FETCH on to us, and we get our
/// own objects back.
#[rstest]
#[case::stream_per_group(STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_sends_a_fetch_on(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Version::Draft18, Version::Draft22)] to: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(BOTH)?;
        let publisher = relay.connect_with(RELAY_PATH, &[from]).await?;
        let subscriber = relay.connect_with(RELAY_PATH, &[to]).await?;
        let request =
            PublishRequest::new(track_name()).with_extensions(TestTrack::track_properties());
        let _published = publisher.publish(request).await?;
        let objects = track.objects();
        let (start, end) = RANGE;
        let filter = LocationFilter::AbsoluteRange { start, end };
        let fetch = async {
            let request = fetch_request(track_name(), filter);
            let mut fetch = loop {
                let mut fetch = subscriber.fetch(request.clone())?;
                match fetch.fetch_ok().await {
                    // The relay does not know the track yet.
                    Err(Error::Request(error))
                        if error.error_code == RequestErrorCode::DOES_NOT_EXIST =>
                    {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    result => {
                        result?;
                        break fetch;
                    }
                }
            };
            let first = fetch_all(&mut fetch).await?;
            // From the cache now.
            let again = fetch_all(&mut subscriber.fetch(request)?).await?;
            anyhow::Ok((first, again))
        };
        let (mut first, mut again) = tokio::select! {
            result = fetch => result?,
            result = answer_fetches(&publisher, &objects) => anyhow::bail!("{result:?}"),
        };
        for object in first.iter_mut().chain(&mut again) {
            // moxygen forgets that it was a datagram if it comes in two pieces.
            if objects[0].subgroup.is_none() && object.subgroup == Some(0) {
                object.subgroup = None;
            }
        }
        assert_fetched(&first, &in_range(&objects));
        assert_fetched(&again, &in_range(&objects));
        for (received, wanted) in first.iter().zip(&in_range(&objects)) {
            assert_eq!(received.extensions, wanted.extensions);
        }
        Ok(())
    })
    .await
}

/// moxygen's text client does not see the end of a FETCH that comes with the last object, and
/// waits for ever.
const BEFORE_END: Duration = Duration::from_millis(50);

/// moxygen's text client asks for a FETCH if its filter begins before the Largest Object.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_subscribes_and_fetches(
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
        let objects = test_track(Mode::Spg, GROUPS, 0);
        let (past, live) = objects.split_at(2);
        let mut ok = SubscribeOk::default();
        ok.largest = past.last().map(Object::location);
        let track = request.accept(ok)?;
        let live = publish(track, live.to_vec(), true, INTERVAL);
        let fetch = async {
            let Some(Request::Fetch(request)) = session.next_request().await? else {
                anyhow::bail!("not a FETCH");
            };
            Ok(serve_fetch(request, past, Extensions::new(), BEFORE_END).await?)
        };
        let (live, fetch) = tokio::join!(live, fetch);
        live?;
        fetch?;
        assert_printed(&client.succeed().await?, &objects);
        Ok(())
    })
    .await
}

/// And for a fill if it should join the track.
#[rstest]
#[case(&["--fill", "--join_start=1"], 6)]
#[case(&["--jrfetch"], 12)]
#[case(&["--jafetch", "--join_start=1"], 6)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_subscribes_with_a_fill(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] args: &[&str],
    #[case] first: usize,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let port = server.port()?;
        let mut client = text_client_with(&[version], port, IS_WEB_TRANSPORT, args)?;
        let session = server.accept().await?;
        // Six in each group. The third group has begun.
        let objects = test_track(Mode::Spg, 4, 0);
        publish_from_the_middle(&session, &objects, 14, Extensions::new(), BEFORE_END).await?;
        // The fill does not say that a group has ended.
        let mut wanted = fetchable(&objects[first..14]);
        wanted.extend_from_slice(&objects[14..]);
        assert_printed(&client.succeed().await?, &wanted);
        Ok(())
    })
    .await
}

/// A GOAWAY for one request. moxygen takes it as the subscriber, and the track goes on. As the
/// publisher it does not know the message yet, and closes the session.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn goaway_for_one_request(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut client = text_client(version, server.port()?)?;
        let session = server.accept().await?;
        let Some(Request::Subscribe(request)) = session.next_request().await? else {
            anyhow::bail!("not a SUBSCRIBE");
        };
        let mut track = request.accept(SubscribeOk::default())?;
        let mut goaway = Goaway::default();
        goaway.new_session_uri = "moqt://localhost:1/other".to_owned();
        track.goaway(goaway)?;
        let objects = test_track(Mode::Spg, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        assert_printed(&client.succeed().await?, &objects);
        assert!(client.has_logged("onRequestStreamGoaway id=0"));

        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let subscriber = relay.connect(RELAY_PATH).await?;
        let track = publisher.publish(PublishRequest::new(track_name())).await?;
        let publish = publish(track, objects, FORWARD, INTERVAL);
        let subscribe = async {
            let mut subscription = subscribe_when_published(&subscriber).await?;
            subscription.goaway(Goaway::default())?;
            anyhow::Ok(subscriber.next_event().await)
        };
        let (_, result) = tokio::join!(publish, subscribe);
        let result = result?;
        // Over WebTransport its control streams end just before, which is a violation too.
        let code = SessionCloseErrorCode::PROTOCOL_VIOLATION;
        let is_closed = matches!(result, Err(Error::Closed { code: with, .. }) if with == code);
        assert!(is_closed, "{result:?}");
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

// ---------------------------------------------------------------------------
// Namespaces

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

/// At draft 18, moxygen wants a length in front of the new prefix, which the draft does not have,
/// and closes the session.
fn can_change_prefix(version: Version) -> bool {
    version != Version::Draft18
}

fn new_prefix(text: &str) -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_track_namespace_prefix(namespace(text))
}

/// Both sides are ours. The relay says when a namespace comes, when it is withdrawn, and when
/// the session of its publisher ends.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_tells_of_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(BOTH)?;
        // The two sides do not have to have the same draft.
        let publisher = relay.connect(RELAY_PATH).await?;
        let subscriber = relay.connect_with(RELAY_PATH, &[version]).await?;
        let publish = async |text| {
            let request = PublishNamespace::new(namespace(text));
            publisher.publish_namespace(request).await
        };
        let first = publish("live/a").await?;
        let _other = publish("other").await?;
        let request = SubscribeNamespace::new(namespace("live"));
        let mut namespaces = subscriber.subscribe_namespace(request).await?;
        assert_eq!(namespaces.next().await?, came("live/a"));
        let second = publish("live/b/c").await?;
        assert_eq!(namespaces.next().await?, came("live/b/c"));
        first.publish_namespace_done();
        assert_eq!(namespaces.next().await?, went("live/a"));
        let again = publish("live/a").await?;
        assert_eq!(namespaces.next().await?, came("live/a"));

        // What has the old and the new prefix is not reported again, but it still ends.
        if can_change_prefix(version) {
            namespaces.request_update(new_prefix("live/b")).await?;
            again.publish_namespace_done();
        } else {
            again.publish_namespace_done();
            assert_eq!(namespaces.next().await?, went("live/a"));
        }
        second.publish_namespace_done();
        assert_eq!(namespaces.next().await?, went("live/b/c"));
        let _third = publish("live/b").await?;
        assert_eq!(namespaces.next().await?, came("live/b"));
        publisher.close().await;
        assert_eq!(namespaces.next().await?, went("live/b"));

        // The session is as good as before.
        drop(namespaces);
        let request = SubscribeNamespace::new(namespace("live"));
        let _namespaces = subscriber.subscribe_namespace(request).await?;
        Ok(())
    })
    .await
}

/// SUBSCRIBE_TRACKS: the relay offers us the tracks that it has, and those that come later.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_offers_all_tracks(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let publisher = relay.connect(RELAY_PATH).await?;
        let subscriber = relay.connect(RELAY_PATH).await?;
        let name = |text, name: &'static str| FullTrackName::new(namespace(text), name);
        let objects = test_track(mode, GROUPS, 0);
        let first = publisher
            .publish(PublishRequest::new(name("live/a", "one")))
            .await?;
        let _other = publisher
            .publish(PublishRequest::new(name("other", "one")))
            .await?;

        let request = SubscribeTracks::new(namespace("live"));
        let mut tracks = subscriber.subscribe_tracks(request).await?;
        let next = async |wanted: FullTrackName| {
            let Some(Request::Publish(request)) = subscriber.next_request().await? else {
                anyhow::bail!("not a PUBLISH");
            };
            ensure!(request.full_track_name == wanted, "{request:?}");
            Ok(Receiver::new(request.accept(PublishOk::default())?))
        };
        let mut received = vec![next(name("live/a", "one")).await?];
        let request = PublishRequest::new(name("live/b", "two"));
        let (second, receiver) =
            tokio::join!(publisher.publish(request), next(name("live/b", "two")));
        received.push(receiver?);

        // Another prefix concerns only the tracks to come.
        let late = if can_change_prefix(version) {
            tracks.request_update(new_prefix("late")).await?;
            "late"
        } else {
            "live/late"
        };
        let request = PublishRequest::new(name(late, "three"));
        let (third, receiver) = tokio::join!(publisher.publish(request), next(name(late, "three")));
        received.push(receiver?);
        // And so does the end.
        drop(tracks);

        let publish = |track| publish(track, objects.clone(), FORWARD, INTERVAL);
        let (first, second, third) =
            tokio::join!(publish(first), publish(second?), publish(third?));
        for published in [first?, second?, third?] {
            assert_eq!(published.sent, objects);
        }
        for receiver in &mut received {
            assert_eq!(receiver.rest().await?, objects);
        }
        Ok(())
    })
    .await
}

/// moxygen's client asks us for all tracks of a namespace, and prints what we offer.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn moxygen_subscribes_to_tracks(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let port = server.port()?;
        let mut client = text_client_with(&[version], port, IS_WEB_TRANSPORT, &["--publish"])?;
        let session = server.accept().await?;
        let request = session.next_request().await?;
        let Some(Request::SubscribeTracks(request)) = request else {
            anyhow::bail!("not a SUBSCRIBE_TRACKS: {request:?}");
        };
        assert_eq!(request.track_namespace_prefix, track_name().track_namespace);
        let mut tracks = request.accept(SubscribeTracksOk::default())?;
        let mut skipped = track_name();
        skipped.track_name = "skipped".into();
        tracks.publish_blocked(&skipped)?;
        let track = session.publish(PublishRequest::new(track_name())).await?;
        let objects = test_track(mode, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        // It does not end before the session does.
        client.wait_for("exit run").await?;
        session.close().await;
        assert_printed(&client.succeed().await?, &objects);
        Ok(())
    })
    .await
}

/// moxygen's own interop tests, for the relay at `port`.
fn interop_client(version: Version, port: u16, test: &str) -> Result<Peer> {
    let scheme = if IS_WEB_TRANSPORT { "https" } else { "moqt" };
    let relay = format!("--relay={scheme}://127.0.0.1:{port}{RELAY_PATH}");
    let test = format!("--test={test}");
    let args = [relay.as_str(), &test, "--tls_disable_verify"];
    start("moq_interop_client", &[version], &args)
}

/// Three of these tests, with us as a relay for namespaces only. In the last one, moxygen subscribes to the
/// namespaces of two publishers, and to those that were there before.
#[rstest]
#[case("announce-only")]
#[case("publish-namespace-done")]
#[case("publish-namespace-multi-publisher-retention")]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn we_relay_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[case] test: &str,
) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut client = interop_client(version, server.port()?, test)?;
        let namespaces = Namespaces::default();
        let serve = async {
            loop {
                let session = server.accept().await?;
                let namespaces = namespaces.clone();
                tokio::spawn(async move { namespaces.serve(session).await });
            }
        };
        let lines = tokio::select! {
            lines = client.succeed() => lines?,
            error = serve => return error,
        };
        assert!(
            lines.iter().any(|line| line.starts_with("ok 1 ")),
            "{lines:?}"
        );
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// The forwarder and the chat

/// One track of ours, once in memory, for moxygen's clients at both drafts and one of ours.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn we_forward_to_several_subscribers(
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(BOTH)?;
        let server = Server::new(BOTH)?;
        let forwarder = Forwarder::new(MoQForwarder::new(track_name()));
        let mut clients = Vec::new();
        for version in [Version::Draft18, Version::Draft22, Version::Draft18] {
            clients.push(text_client(version, server.port()?)?);
            serve_next(&forwarder, server.accept().await?).await?;
        }
        // The last one is moxygen's relay, with a subscriber of ours.
        let to_relay = relay.connect(RELAY_PATH).await?;
        let request = PublishNamespace::new(track_name().track_namespace);
        let _namespace = to_relay.publish_namespace(request).await?;
        let subscriber = relay.connect(RELAY_PATH).await?;
        let (subscription, served) = tokio::join!(
            subscribe_when_published(&subscriber),
            serve_next(&forwarder, to_relay.clone())
        );
        served?;
        let mut receiver = Receiver::new(subscription?);
        assert_eq!(forwarder.with(|it, _| it.num_forwarding_subscribers()), 4);

        let objects = test_track(mode, GROUPS, 0);
        let (published, received) = tokio::join!(
            publish_to(&forwarder, objects.clone(), INTERVAL),
            receiver.rest()
        );
        published?;
        assert_eq!(received?, objects);
        for mut client in clients {
            assert_printed(&client.succeed().await?, &objects);
        }
        Ok(())
    })
    .await
}

/// moxygen's date server, as a client of the relay at `port`.
fn date_publisher(version: Version, port: u16, mode: Mode, more: &[&str]) -> Result<Peer> {
    let args = [
        format!("--relay_url=https://127.0.0.1:{port}{RELAY_PATH}"),
        format!("--port={}", free_port()?),
        format!("--mode={}", mode.name()),
        format!("--interval_ms={}", TICK.as_millis()),
    ];
    let mut args: Vec<_> = args.iter().map(String::as_str).collect();
    args.push("--insecure");
    args.extend(without_web_transport(IS_WEB_TRANSPORT));
    args.extend(more);
    start("moqdateserver", &[version], &args)
}

/// A client prints the time without a gap.
async fn assert_seconds(client: &Peer) {
    // Each second is a number. Between two minutes there is a date, and an end.
    let seconds = loop {
        let lines = client.lines();
        let seconds = lines.iter().filter_map(|line| line.parse::<u64>().ok());
        let seconds: Vec<_> = seconds.collect();
        if seconds.len() >= 20 {
            break seconds;
        }
        tokio::time::sleep(TICK).await;
    };
    for pair in seconds.windows(2) {
        assert!(pair[1] == pair[0] + 1 || pair[1] == 0, "{seconds:?}");
    }
}

/// A track of moxygen's publisher goes through our forwarder to moxygen's clients.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn we_forward_from_moxygen_to_moxygen(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Mode::Spg, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let server = Server::new(BOTH)?;
        let _publisher = date_publisher(from, server.port()?, mode, &["--publish"])?;
        let source = server.accept().await?;
        let request = loop {
            match source.next_request().await?.context("no PUBLISH")? {
                Request::Publish(request) => break request,
                Request::PublishNamespace(request) => {
                    // It is there as long as the session.
                    std::mem::forget(request.accept(PublishNamespaceOk::default())?);
                }
                request => anyhow::bail!("not a PUBLISH: {request:?}"),
            }
        };
        ensure!(request.full_track_name == track_name());
        let (largest, extensions) = (request.largest, request.extensions.clone());
        let forwarder = MoQForwarder::with_track(track_name(), largest, extensions);
        let forwarder = Forwarder::new(forwarder);
        let mut subscription = request.accept(PublishOk::default())?;
        let forward = forward(&forwarder, &mut subscription);

        let receive = async {
            let mut clients = Vec::new();
            for version in [Version::Draft18, Version::Draft22] {
                clients.push(text_client(version, server.port()?)?);
                serve_next(&forwarder, server.accept().await?).await?;
            }
            for client in &clients {
                assert_seconds(client).await;
            }
            anyhow::Ok(())
        };
        tokio::select! {
            result = forward => anyhow::bail!("the track has ended: {result:?}"),
            result = receive => result,
        }
    })
    .await
}

/// moxygen's chat.
fn chat_client(version: Version, port: u16, username: &str) -> Result<Peer> {
    let url = format!("--connect_url=https://127.0.0.1:{port}{RELAY_PATH}");
    let username = format!("--username={username}");
    let mut args = vec![
        url.as_str(),
        "--insecure",
        "--connect_timeout=10000",
        "--chat_id=room",
        "--device=phone",
        &username,
    ];
    args.extend(without_web_transport(IS_WEB_TRANSPORT));
    start("moqchatclient", &[version], &args)
}

/// Until moxygen's client has said goodbye.
async fn chat_with_alice(
    alice: &mut Peer,
    bob: &Chat,
    events: &mut mpsc::Receiver<ChatEvent>,
) -> Result<()> {
    let person = Person::new("alice", "phone");
    assert_eq!(events.recv().await, Some(ChatEvent::Joined(person.clone())));
    while bob.listeners() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for line in ["hello alice", "how are you?"] {
        bob.say(line)?;
        alice.wait_for(&format!("bob: {line}")).await?;
    }
    alice.say("hello bob").await?;
    let said = ChatEvent::Said(person.clone(), "hello bob".to_owned());
    assert_eq!(events.recv().await, Some(said));
    alice.say("/leave").await?;
    assert_eq!(events.recv().await, Some(ChatEvent::Left(person)));
    alice.succeed().await?;
    Ok(())
}

/// Without a relay: moxygen's client connects to us.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn we_chat(#[values(Version::Draft18, Version::Draft22)] version: Version) -> Result<()> {
    in_time(async {
        let server = Server::new(&[version])?;
        let mut alice = chat_client(version, server.port()?, "alice")?;
        let session = server.accept().await?;
        let (sender, mut events) = mpsc::channel(16);
        let bob = Chat::new("room", "bob", "laptop", sender);
        let run = tokio::spawn({
            let bob = bob.clone();
            async move { bob.run(session).await }
        });
        chat_with_alice(&mut alice, &bob, &mut events).await?;
        let result = run.await?;
        // Before moxygen closes a session of WebTransport, it stops our control stream, which is
        // against the draft.
        let violation = SessionCloseErrorCode::PROTOCOL_VIOLATION;
        let is_early_stop =
            matches!(&result, Err(Error::Closed { code, .. }) if *code == violation);
        ensure!(
            result.is_ok() || IS_WEB_TRANSPORT && is_early_stop,
            "{result:?}"
        );
        Ok(())
    })
    .await
}

/// Three of us in the relay of moxygen, one of them with moxygen's client.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn relay_with_a_chat(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let (sender, mut bobs_events) = mpsc::channel(16);
        let bob = Chat::new("room", "bob", "laptop", sender);
        let (sender, mut carols_events) = mpsc::channel(16);
        let carol = Chat::new("room", "carol", "tablet", sender);
        let mut sessions = tokio::task::JoinSet::new();
        for chat in [&bob, &carol] {
            let session = relay.connect(RELAY_PATH).await?;
            let chat = chat.clone();
            sessions.spawn(async move { chat.run(session).await });
        }
        let is_carol = Person::new("carol", "tablet");
        let is_bob = Person::new("bob", "laptop");
        assert_eq!(
            bobs_events.recv().await,
            Some(ChatEvent::Joined(is_carol.clone()))
        );
        assert_eq!(
            carols_events.recv().await,
            Some(ChatEvent::Joined(is_bob.clone()))
        );
        while carol.listeners() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        carol.say("hi bob")?;
        let said = ChatEvent::Said(is_carol.clone(), "hi bob".to_owned());
        assert_eq!(bobs_events.recv().await, Some(said));
        carol.leave()?;
        assert_eq!(bobs_events.recv().await, Some(ChatEvent::Left(is_carol)));
        sessions.join_next().await.context("nobody")???;

        let mut alice = chat_client(version, relay.port, "alice")?;
        chat_with_alice(&mut alice, &bob, &mut bobs_events).await?;
        bob.leave()?;
        sessions.join_next().await.context("nobody")???;
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// Our relay, between programs of moxygen

/// All of moxygen's own interop tests.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_and_their_interop_tests(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(
        "setup-only",
        "announce-only",
        "subscribe-error",
        "announce-subscribe",
        "publish-namespace-done",
        "publish-namespace-multi-publisher-retention",
        "subscribe-before-announce"
    )]
    test: &str,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(&[version])?;
        let lines = interop_client(version, relay.port()?, test)?
            .succeed()
            .await?;
        assert!(
            lines.iter().any(|line| line.starts_with("ok 1 ")),
            "{lines:?}"
        );
        Ok(())
    })
    .await
}

/// One publisher, and clients at both drafts. The publisher offers its track with PUBLISH, or
/// only says that it has the namespace.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_tells_the_time(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
    #[values(false, true)] publishes: bool,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let more: &[&str] = if publishes { &["--publish"] } else { &[] };
        let _publisher = date_publisher(from, relay.port()?, mode, more)?;
        // A client of moxygen gives up if there is no track yet.
        let session = relay.connect().await?;
        let request = SubscribeNamespace::new(track_name().track_namespace);
        let mut namespaces = session.subscribe_namespace(request).await?;
        if publishes {
            relay.wait_until(|relay| relay.num_tracks() == 1).await;
        } else {
            ensure!(matches!(
                namespaces.next().await?,
                Some(NamespaceEvent::Namespace(_))
            ));
        }
        let clients = [Version::Draft18, Version::Draft22, Version::Draft18]
            .map(|version| text_client(version, relay.port().unwrap_or_default()));
        for client in clients {
            assert_seconds(&client?).await;
        }
        relay.wait_until(|relay| relay.num_tracks() <= 1).await;
        Ok(())
    })
    .await
}

/// moxygen's test client wants the groups in their order, although each has a stream of its own.
/// Its code says that this can fail without a reason. On a busy machine it does, and then `test`
/// runs once more. Every other failure counts.
async fn until_in_order(test: impl AsyncFn() -> Result<Peer>) -> Result<()> {
    const TRIES: usize = 5;
    for _ in 1..TRIES {
        let mut client = test().await?;
        if !client.has_logged("reason: Group Mismatch") {
            return assert_success(&mut client).await;
        }
    }
    assert_success(&mut test().await?).await
}

/// moxygen looks at every object that our relay sends.
#[rstest]
#[case::stream_per_group(SMALL_STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_keeps_their_objects(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Version::Draft18, Version::Draft22)] to: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(until_in_order(async || {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let mut publisher = test_publisher(&track, from, port)?;
        relay.wait_until(|relay| relay.num_tracks() == 1).await;
        let mut subscriber = test_client_for(&track, to, port, Vec::new())?;
        subscriber.finish().await?;
        publisher.succeed().await?;
        Ok(subscriber)
    }))
    .await
}

/// moxygen's test server is behind our relay. A FETCH and a joining subscriber find their objects,
/// once from the server, and then from the cache.
#[rstest]
#[case::stream_per_group(MEDIUM_STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_fetches_from_them(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Version::Draft18, Version::Draft22)] to: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let relay_url = format!("--relay_url=https://127.0.0.1:{port}{RELAY_PATH}");
        let transport = format!("--transport={}", transport_name());
        let args = [
            relay_url.as_str(),
            &transport,
            "--relay_connect_timeout=10000",
        ];
        let _server = TheirServer::start("moqtest_server", &[from], &args)?;
        let session = relay.connect().await?;
        let request = SubscribeNamespace::new(TrackNamespace::default());
        let mut namespaces = session.subscribe_namespace(request).await?;
        let event = namespaces.next().await?;
        ensure!(
            matches!(event, Some(NamespaceEvent::Namespace(_))),
            "{event:?}"
        );
        for _ in 0..2 {
            let args = vec!["--request=fetch".to_owned()];
            assert_success(&mut test_client_for(&track, to, port, args)?).await?;
        }
        Ok(())
    })
    .await
}

/// moxygen's client asks for all tracks of a namespace, and offers one in another session.
#[rstest]
#[case::stream_per_group(SMALL_STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_offers_their_track(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values("subscribe_first", "publish_first")] order: &str,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(until_in_order(async || {
        let relay = RelayServer::new(&[version])?;
        let args = vec![
            "--request=publish".to_owned(),
            format!("--publish_order={order}"),
        ];
        let mut client = test_client_for(&track, version, relay.port()?, args)?;
        client.finish().await?;
        Ok(client)
    }))
    .await
}

/// Our own publisher, and clients of moxygen on this transport and on the other one if the relay
/// has both.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_between_us_and_them(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(Mode::Spg, Mode::Spo, Mode::Datagram)] mode: Mode,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let publisher = relay.connect_with(&[from]).await?;
        let track = publisher.publish(PublishRequest::new(track_name())).await?;
        let mut track = OpenTrack::from(track);
        let mut clients = Vec::new();
        for (version, is_web_transport) in [
            (Version::Draft18, IS_WEB_TRANSPORT),
            (Version::Draft22, IS_WEB_TRANSPORT),
            (Version::Draft22, false),
        ] {
            let port = relay.port()?;
            clients.push(text_client_with(&[version], port, is_web_transport, &[])?);
        }
        // At draft 22, the first one says that nobody wants the track yet.
        let mut is_wanted = false;
        while !is_wanted {
            let update = track.updates.next().await?.context("no update")?;
            is_wanted = update.params.forward == Some(true);
            update.accept(RequestUpdateOk::default())?;
        }
        for client in &mut clients {
            client.wait_for("] requestID=").await?;
        }
        let objects = test_track(mode, GROUPS, 0);
        publish(track, objects.clone(), true, INTERVAL).await?;
        for mut client in clients {
            assert_printed(&client.succeed().await?, &objects);
        }
        Ok(())
    })
    .await
}

/// moxygen's clients come first, and give their publisher some time.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_lets_them_wait(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(false, true)] publishes: bool,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let args = ["--rendezvous_timeout=10000"];
        let mut clients = Vec::new();
        for version in [Version::Draft18, Version::Draft22] {
            clients.push(text_client_with(&[version], port, IS_WEB_TRANSPORT, &args)?);
        }
        for client in &mut clients {
            client.wait_for("] subscribe sess").await?;
        }
        relay.wait_until(|relay| relay.num_tracks() == 1).await;
        let more: &[&str] = if publishes { &["--publish"] } else { &[] };
        let _publisher = date_publisher(from, port, Mode::Spg, more)?;
        for client in &clients {
            assert_seconds(client).await;
        }
        Ok(())
    })
    .await
}

/// Each kind of filter that selects objects, and two sets of them.
fn filters_for(track: &TestTrack) -> Vec<Filtered> {
    let priority = |object: &Object| object.priority.unwrap_or(TRACK_PRIORITY);
    // Its values are random.
    let property = 2 * u64::try_from(track.extensions.0).unwrap_or(500);
    let filter = |filter: Result<RangeFilter, _>| filter.expect("a valid filter");
    vec![
        Filtered::new(vec![], |_| true),
        Filtered::new(
            vec![filter(RangeFilter::object_id(0, [2..=3, 8..=u64::MAX]))],
            |object| matches!(object.id, 2 | 3 | 8..),
        ),
        Filtered::new(
            vec![filter(RangeFilter::subgroup(0, once(1..=4)))],
            |object| matches!(object.subgroup, Some(1..=4)),
        ),
        Filtered::new(
            vec![filter(RangeFilter::priority(
                0,
                once(TRACK_PRIORITY + 1..=u8::MAX),
            ))],
            move |object| priority(object) > TRACK_PRIORITY,
        ),
        Filtered::new(
            vec![filter(RangeFilter::object_property(
                0,
                property,
                once(0..=u64::MAX),
            ))],
            move |object| types(&object.extensions).contains(&property),
        ),
        Filtered::new(
            vec![
                filter(RangeFilter::priority(3, once(0..=TRACK_PRIORITY))),
                filter(RangeFilter::object_id(3, once(3..=3))),
                filter(RangeFilter::object_id(7, once(6..=9))),
            ],
            move |object| match object.id {
                3 => priority(object) <= TRACK_PRIORITY,
                id => (6..=9).contains(&id),
            },
        ),
    ]
}

/// moxygen has no Range Filters, but its tracks have all that they look at. The relay gives each of
/// our subscribers what it wants, first live, and then from the cache.
#[rstest]
#[case::stream_per_group(SMALL_STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[case::datagrams(DATAGRAMS)]
#[case::ends_of_groups(ENDS_OF_GROUPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_filters_their_objects(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let mut subscribers = Vec::new();
        for filtered in filters_for(&track) {
            let filters = filtered.filters.clone();
            let task = subscribe_filtered(&relay, track.name(), filters).await?;
            subscribers.push((filtered, task));
        }
        let mut publisher = test_publisher(&track, from, relay.port()?)?;
        let objects = track.objects();
        let session = relay.connect_with(&[Version::Draft22]).await?;
        // The publisher has gone by then, so this can only want what the cache knows.
        let (first, last) = (track.first_object, fetchable(&objects));
        let last = last.last().context("no objects")?.location();
        let groups = (0..=track.last_group).step_by(track.group_increment as usize);
        let ranges: Vec<_> = groups
            .map(|group| LocationFilter::AbsoluteRange {
                start: AbsoluteLocation::new(group, first),
                end: AbsoluteLocation::new(group, last.object),
            })
            .collect();
        for (filtered, task) in subscribers {
            let wanted = filtered.of(&objects);
            assert_same(&task.await??, &wanted, TRACK_PRIORITY);
            let filters = filtered.filters;
            let mut received = Vec::new();
            for range in &ranges {
                let part = fetch_filtered(&session, track.name(), *range, filters.clone());
                received.extend(part.await?);
            }
            assert_fetched(&received, &fetchable(&wanted));
        }
        publisher.succeed().await?;
        Ok(())
    })
    .await
}

/// Our FETCH wants a few objects of moxygen's server. The relay gets all of them, and moxygen's
/// client finds nothing missing in the cache.
#[rstest]
#[case::stream_per_group(MEDIUM_STREAM_PER_GROUP)]
#[case::stream_per_object(STREAM_PER_OBJECT)]
#[case::two_streams_and_gaps(TWO_STREAMS_AND_GAPS)]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_filters_what_it_fetches_from_them(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[case] track: TestTrack,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let relay_url = format!("--relay_url=https://127.0.0.1:{port}{RELAY_PATH}");
        let transport = format!("--transport={}", transport_name());
        let args = [
            relay_url.as_str(),
            &transport,
            "--relay_connect_timeout=10000",
        ];
        let _server = TheirServer::start("moqtest_server", &[from], &args)?;
        let session = relay.connect_with(&[Version::Draft22]).await?;
        let request = SubscribeNamespace::new(TrackNamespace::default());
        let mut namespaces = session.subscribe_namespace(request).await?;
        let event = namespaces.next().await?;
        ensure!(
            matches!(event, Some(NamespaceEvent::Namespace(_))),
            "{event:?}"
        );
        let mut objects = track.objects();
        for object in &mut objects {
            // moxygen has no way to say a priority for a FETCH, and writes its default.
            object.priority = Some(128);
        }
        let range = LocationFilter::AbsoluteRange {
            start: RANGE.0,
            end: RANGE.1,
        };
        for filtered in filters_for(&track).into_iter().rev() {
            let filters = filtered.filters.clone();
            let received = fetch_filtered(&session, track.name(), range, filters).await?;
            assert_fetched(&received, &in_range(&filtered.of(&objects)));
        }
        let args = vec!["--request=fetch".to_owned()];
        assert_success(&mut test_client_for(&track, Version::Draft22, port, args)?).await
    })
    .await
}

/// Track filters look at the properties in moxygen's PUBLISH. With timestamps, it has one: how many of
/// them make a second.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_offers_their_track_if_it_passes(
    #[values(Version::Draft18, Version::Draft22)] from: Version,
    #[values(false, true)] passes: bool,
) -> Result<()> {
    const TIMESCALE: u64 = 0x2C7A_51E0;
    const MICROSECONDS: u64 = 1_000_000;
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let track = SMALL_STREAM_PER_GROUP;
        let subscriber = relay.connect_with(&[Version::Draft22]).await?;
        let wanted = if passes { MICROSECONDS } else { 1000 };
        let request = SubscribeTracks::new(TrackNamespace::default()).with_params(
            SubscribeTracksParameters::default().with_range_filters(vec![
                RangeFilter::track_property(0, TIMESCALE, once(wanted..=wanted))?,
                RangeFilter::object_id(0, once(4..=4))?,
            ]),
        );
        let _tracks = subscriber.subscribe_tracks(request).await?;
        let port = relay.port()?;
        let args = ["--include_timestamp_extension"];
        let mut publisher = test_publisher_with(&track, from, port, &args)?;
        relay.wait_until(|relay| relay.num_tracks() == 1).await;
        // It comes later than the one of moxygen, and it always passes.
        let ours = relay.connect().await?;
        let request = PublishRequest::new(track_name()).with_extensions(encode_properties([(
            TIMESCALE,
            PropertyValue::Integer(wanted),
        )])?);
        let _ours = ours.publish(request).await?;
        let Some(Request::Publish(request)) = subscriber.next_request().await? else {
            anyhow::bail!("not a PUBLISH");
        };
        if !passes {
            assert_eq!(request.full_track_name, track_name());
            return Ok(());
        }
        assert_eq!(request.full_track_name, track.name());
        let subscription = request.accept(PublishOk::default())?;
        let received = Receiver::new(subscription).rest().await?;
        let mut wanted = track.objects();
        wanted.retain(|object| object.id == 4);
        assert_same(&received, &wanted, TRACK_PRIORITY);
        publisher.succeed().await?;
        Ok(())
    })
    .await
}

/// moxygen's relay does not say that it takes filters, so it gets none, and the session goes on.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn they_get_no_filters(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = TheirServer::relay(&[version])?;
        let session = relay.connect(RELAY_PATH).await?;
        ensure_no_filters_go_to(&session).await?;
        let result = session.subscribe(next_object(track_name())).await;
        ensure!(matches!(result, Err(Error::Request(_))), "{result:?}");
        Ok(())
    })
    .await
}

/// Two of moxygen, at different drafts, and one of us.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_with_a_chat() -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(BOTH)?;
        let port = relay.port()?;
        let (sender, mut events) = mpsc::channel(16);
        let bob = Chat::new("room", "bob", "laptop", sender);
        let session = relay.connect().await?;
        let run = tokio::spawn({
            let bob = bob.clone();
            async move { bob.run(session).await }
        });
        let mut carol = chat_client(Version::Draft18, port, "carol")?;
        let is_carol = Person::new("carol", "phone");
        assert_eq!(events.recv().await, Some(ChatEvent::Joined(is_carol)));
        while bob.listeners() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        bob.say("hello carol")?;
        carol.wait_for("bob: hello carol").await?;

        let mut alice = chat_client(Version::Draft22, port, "alice")?;
        // Bob cannot tell whether she hears him, since the relay is his only listener. Her first
        // two requests are about namespaces, and these are for the tracks of bob and carol.
        for request_id in [4, 6] {
            alice
                .wait_for(&format!("onSubscribeOk id={request_id} "))
                .await?;
        }
        chat_with_alice(&mut alice, &bob, &mut events).await?;
        carol.wait_for("alice: hello bob").await?;
        carol.say("/leave").await?;
        carol.succeed().await?;
        bob.leave()?;
        run.await??;
        Ok(())
    })
    .await
}

/// moxygen's client leaves when our relay says so.
#[rstest]
#[tokio::test]
#[ignore = "needs moxygen"]
async fn our_relay_goes_away(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) -> Result<()> {
    in_time(async {
        let relay = RelayServer::new(&[version])?;
        let _publisher = date_publisher(version, relay.port()?, Mode::Spg, &["--publish"])?;
        relay.wait_until(|relay| relay.num_tracks() == 1).await;
        let mut client = text_client(version, relay.port()?)?;
        assert_seconds(&client).await;
        relay.goaway();
        client.wait_for("Goaway uri=").await?;
        client.succeed().await?;
        relay.close().await;
        Ok(())
    })
    .await
}
