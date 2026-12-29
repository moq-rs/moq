//! `moqt` with the programs of moxygen, over plain QUIC or over WebTransport: its relay, its clients and its
//! servers. README.md says how to build them.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use moq_interop::{
    Certificate, IS_WEB_TRANSPORT, Mode, Object, Peer, Receiver, Server, connect, draft, free_port,
    in_time, programs, publish, test_track, track_name,
};
use moqt::proto::{
    FullTrackName, LocationFilter, ObjectStatus, PublishDoneStatusCode, PublishRequest,
    RequestErrorCode, RequestUpdateParameters, SubscribeOk, SubscribeRequest, TrackNamespace,
    Version,
};
use moqt::{Error, MoQSession, Request, SubscriptionHandle};
use rstest::rstest;

const GROUPS: u64 = 3;
const INTERVAL: Duration = Duration::from_millis(20);
/// Of moxygen's date server. It must divide a minute.
const TICK: Duration = Duration::from_millis(50);
const RELAY_PATH: &str = "/moq-relay";
const TEST_PATH: &str = "/test";
/// What `forward` is for a relay when it has no subscribers. At draft 18 it says so in
/// PUBLISH_OK, at draft 22 in a REQUEST_UPDATE that follows.
const FORWARD: bool = false;

fn start(program: &str, version: Version, args: &[&str]) -> Result<Peer> {
    let program = programs("MOXYGEN_BIN", "moxygen").join(program);
    let versions = format!("--versions={}", draft(version));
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
    version: Version,
    _peer: Peer,
}

impl TheirServer {
    fn start(program: &str, version: Version, args: &[&str]) -> Result<Self> {
        let (port, certificate) = (free_port()?, Certificate::new()?);
        let cert = format!("--cert={}", certificate.cert.display());
        let key = format!("--key={}", certificate.key.display());
        let port_is = format!("--port={port}");
        let mut all = vec![cert.as_str(), &key, &port_is];
        all.extend(args);
        let peer = start(program, version, &all)?;
        Ok(Self {
            port,
            certificate,
            version,
            _peer: peer,
        })
    }

    fn relay(version: Version) -> Result<Self> {
        Self::start("moqrelayserver", version, &[])
    }

    async fn connect(&self, path: &str) -> Result<MoQSession> {
        connect(self.port, path, &self.certificate, self.version).await
    }
}

/// Without it, a client of moxygen uses WebTransport.
fn without_web_transport() -> Option<&'static str> {
    (!IS_WEB_TRANSPORT).then_some("--quic_transport")
}

/// moxygen's client. It prints the objects, and ends with the track.
fn text_client(version: Version, port: u16) -> Result<Peer> {
    let url = format!("--connect_url=https://127.0.0.1:{port}{RELAY_PATH}");
    let mut args = vec![
        url.as_str(),
        "--insecure",
        "--connect_timeout=10000",
        "--track_namespace=moq-date",
        "--track_name=date",
    ];
    args.extend(without_web_transport());
    start("moqtextclient", version, &args)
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
        let relay = TheirServer::relay(version)?;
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
        let relay = TheirServer::relay(version)?;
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
        let relay = TheirServer::relay(version)?;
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
        args.extend(without_web_transport());
        let _publisher = start("moqdateserver", version, &args)?;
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
        let server = Server::new(version)?;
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
        let relay = TheirServer::relay(version)?;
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
            // Objects per group.
            10,
            self.size_of_first as u64,
            self.size_of_others as u64,
            // Milliseconds between objects.
            5,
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
        let object = |(group, id)| {
            let subgroup = match self.preference {
                0 => Some(0),
                1 => Some(id),
                2 => Some(id % 2),
                _ => None,
            };
            if self.ends_groups && Some(id) == last {
                let status = ObjectStatus::EndOfGroup;
                return Object::new(group, id, subgroup, status, Vec::new().into());
            }
            let size = if id == self.first_object {
                self.size_of_first
            } else {
                self.size_of_others
            };
            let payload = Self::payload(size).into();
            Object::new(group, id, subgroup, ObjectStatus::Normal, payload)
        };
        locations.map(object).collect()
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
        let server = TheirServer::start("moqtest_server", version, &[])?;
        let session = server.connect(TEST_PATH).await?;
        let subscription = session.subscribe(next_object(track.name())).await?;
        let received = Receiver::new(subscription).rest().await?;
        let wanted = track.objects();
        let locations = |objects: &[Object]| -> Vec<_> {
            let location = |object: &Object| (object.location(), object.subgroup, object.status);
            objects.iter().map(location).collect()
        };
        assert_eq!(locations(&received), locations(&wanted));
        assert!(received == wanted, "not the same payloads");
        Ok(())
    })
    .await
}
