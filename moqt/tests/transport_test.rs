//! Sessions on a transport that is not QUIC, and has nothing to do with packets: like an
//! async library with a future for each read and write. A session knows a transport only
//! by its traits, so this needs no feature.

#[allow(dead_code)]
#[path = "common/network.rs"]
mod network;
#[allow(dead_code)]
#[path = "common/runtime.rs"]
mod runtime;

use std::collections::{BTreeMap, VecDeque};
use std::error::Error as _;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::code::{PublishDoneStatusCode, ResetStreamErrorCode, SessionCloseErrorCode};
use moqt::proto::message::{Fetch, PublishDone, SubscribeOk, SubscribeRequest};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqt::proto::settings::MoQSettings;
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::proto::transport::{StreamId, TransportAction, TransportInput, TransportType};
use moqt::proto::{Timed, Version};
use moqt::{
    Config, Connected, Connection, Error, MoQTSession, MoQUri, Request, Runtime, Transport,
    TransportError,
};
use rstest::rstest;

use runtime::{Slot, TestRuntime, timeout};

const URI: &str = "moqt://relay.test/live";

/// Every read and write takes this long.
const DELAY: Duration = Duration::from_millis(1);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

#[derive(Debug, thiserror::Error)]
#[error("the cable is cut")]
struct CableIsCut;

// ---------------------------------------------------------------------------
// The library

/// From one side to the other.
#[derive(Debug)]
struct Queue<T>(Mutex<(VecDeque<T>, Option<Waker>)>);

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self(Mutex::new((VecDeque::new(), None)))
    }
}

impl<T> Queue<T> {
    fn push(&self, item: T) {
        let mut inner = self.0.lock().unwrap();
        inner.0.push_back(item);
        if let Some(waker) = inner.1.take() {
            waker.wake();
        }
    }

    fn poll_pop(&self, cx: &mut Context<'_>) -> Poll<T> {
        let mut inner = self.0.lock().unwrap();
        if let Some(item) = inner.0.pop_front() {
            return Poll::Ready(item);
        }
        inner.1 = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[derive(Debug)]
enum Chunk {
    Data(Bytes, bool),
    Reset(ResetStreamErrorCode),
}

/// One direction of a stream.
#[derive(Debug, Default)]
struct Half {
    chunks: Queue<Chunk>,
    /// Against the direction of the data.
    stops: Queue<ResetStreamErrorCode>,
}

#[derive(Debug)]
enum Incoming {
    /// What the other side has opened: to read from, and to write to.
    Stream(u64, Arc<Half>, Option<Arc<Half>>),
    Datagram(Bytes),
    /// `None`: the other side is gone.
    End(Option<SessionCloseErrorCode>),
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

fn read(half: Arc<Half>) -> BoxFuture<Chunk> {
    Box::pin(async move { poll_fn(|cx| half.chunks.poll_pop(cx)).await })
}

fn write(runtime: &TestRuntime, half: Arc<Half>, data: Bytes, fin: bool) -> BoxFuture<(u64, bool)> {
    let sleep = runtime.sleep(DELAY);
    Box::pin(async move {
        sleep.await;
        let len = data.len() as u64;
        half.chunks.push(Chunk::Data(data, fin));
        (len, fin)
    })
}

// ---------------------------------------------------------------------------
// The connection

/// What the handshake says, and when the connection breaks.
#[derive(Debug, Clone)]
struct Script {
    connected: Connected,
    /// After so many results.
    breaks_after: Option<usize>,
}

impl Script {
    fn new(version: Version) -> Self {
        let connected = Connected::new(Some(version), TransportType::WebTransport, true);
        Self {
            connected,
            breaks_after: None,
        }
    }
}

struct Sender {
    half: Arc<Half>,
    waiting: VecDeque<(Bytes, bool)>,
    /// Returns the length, and whether it was the last one.
    write: Option<BoxFuture<(u64, bool)>>,
    total: u64,
}

struct Receiver {
    half: Arc<Half>,
    read: BoxFuture<Chunk>,
    is_readable: bool,
}

struct TestConnection {
    runtime: TestRuntime,
    script: Script,
    incoming: Arc<Queue<Incoming>>,
    outgoing: Arc<Queue<Incoming>>,
    inputs: VecDeque<TransportInput>,
    senders: BTreeMap<StreamId, Sender>,
    receivers: BTreeMap<StreamId, Receiver>,
    results: usize,
    is_broken: bool,
    is_over: bool,
    meanwhile: Hook,
}

type Action = Box<dyn FnOnce() + Send>;

/// Happens in the middle of a round of the driver, as if another thread did it.
#[derive(Clone, Default)]
struct Hook(Arc<Mutex<Option<Action>>>);

impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hook")
    }
}

impl std::fmt::Debug for TestConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestConnection")
    }
}

impl TestConnection {
    fn pair(runtime: &TestRuntime, scripts: [Script; 2]) -> [Self; 2] {
        let (a, b): (Arc<Queue<_>>, Arc<Queue<_>>) = Default::default();
        let [first, second] = scripts;
        let new = |script, incoming: &Arc<Queue<_>>, outgoing: &Arc<Queue<_>>| Self {
            runtime: runtime.clone(),
            script,
            incoming: incoming.clone(),
            outgoing: outgoing.clone(),
            inputs: [
                TransportInput::UniStreamCredit { additional: 100 },
                TransportInput::BidiStreamCredit { additional: 100 },
                TransportInput::MaxDatagramSize(Some(1200)),
            ]
            .into(),
            senders: BTreeMap::new(),
            receivers: BTreeMap::new(),
            results: 0,
            is_broken: false,
            is_over: false,
            meanwhile: Hook::default(),
        };
        [new(first, &a, &b), new(second, &b, &a)]
    }

    fn breaks(&mut self) -> bool {
        self.is_broken |= self.script.breaks_after == Some(self.results);
        self.results += 1;
        self.is_broken
    }

    fn add_sender(&mut self, stream_id: StreamId, half: Arc<Half>) {
        let sender = Sender {
            half,
            waiting: VecDeque::new(),
            write: None,
            total: 0,
        };
        self.senders.insert(stream_id, sender);
    }

    fn add_receiver(&mut self, stream_id: StreamId, half: Arc<Half>) {
        let receiver = Receiver {
            read: read(half.clone()),
            half,
            is_readable: true,
        };
        self.receivers.insert(stream_id, receiver);
    }

    fn create(&mut self, stream_id: StreamId, is_bidi: bool) {
        let StreamId::Local(id) = stream_id else {
            panic!("{stream_id:?} is not ours");
        };
        let there = Arc::new(Half::default());
        let back = is_bidi.then(|| Arc::new(Half::default()));
        self.add_sender(stream_id, there.clone());
        if let Some(back) = &back {
            self.add_receiver(stream_id, back.clone());
        }
        self.outgoing.push(Incoming::Stream(id, there, back));
    }

    fn on_incoming(&mut self, incoming: Incoming) {
        let input = match incoming {
            Incoming::Stream(id, there, back) => {
                let stream_id = StreamId::Peer(id);
                self.add_receiver(stream_id, there);
                match back {
                    Some(back) => {
                        self.add_sender(stream_id, back);
                        TransportInput::NewBidiStream { stream_id }
                    }
                    None => TransportInput::NewUniStream { stream_id },
                }
            }
            Incoming::Datagram(data) => TransportInput::Datagram(data),
            Incoming::End(code) => TransportInput::SessionEnd { code },
        };
        self.inputs.push_back(input);
    }

    /// Goes on with every read and write.
    fn work(&mut self, cx: &mut Context<'_>) {
        let inputs = &mut self.inputs;
        let runtime = &self.runtime;
        self.senders.retain(|&stream_id, sender| {
            if let Poll::Ready(code) = sender.half.stops.poll_pop(cx) {
                inputs.push_back(TransportInput::StopSending { stream_id, code });
                return false;
            }
            loop {
                if sender.write.is_none()
                    && let Some((data, fin)) = sender.waiting.pop_front()
                {
                    sender.write = Some(write(runtime, sender.half.clone(), data, fin));
                }
                let Some(write) = &mut sender.write else {
                    return true;
                };
                let Poll::Ready((len, fin)) = write.as_mut().poll(cx) else {
                    return true;
                };
                sender.write = None;
                sender.total += len;
                let total = sender.total;
                inputs.push_back(TransportInput::Written { stream_id, total });
                if fin {
                    inputs.push_back(TransportInput::Finished { stream_id });
                    return false;
                }
            }
        });
        self.receivers.retain(|&stream_id, receiver| {
            while receiver.is_readable {
                let Poll::Ready(chunk) = receiver.read.as_mut().poll(cx) else {
                    return true;
                };
                match chunk {
                    Chunk::Data(data, fin) => {
                        inputs.push_back(TransportInput::StreamData {
                            stream_id,
                            data,
                            fin,
                        });
                        if fin {
                            return false;
                        }
                        receiver.read = read(receiver.half.clone());
                    }
                    Chunk::Reset(code) => {
                        inputs.push_back(TransportInput::ResetStream { stream_id, code });
                        return false;
                    }
                }
            }
            true
        });
    }
}

impl Connection for TestConnection {
    fn poll_connected(&mut self, _: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        if self.breaks() {
            return Poll::Ready(Err(TransportError::new(CableIsCut)));
        }
        Poll::Ready(Ok(self.script.connected.clone()))
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        if self.is_over {
            return Poll::Pending;
        }
        while let Poll::Ready(incoming) = self.incoming.poll_pop(cx) {
            self.on_incoming(incoming);
        }
        self.work(cx);
        if self.inputs.is_empty() {
            if let Some(meanwhile) = self.meanwhile.0.lock().unwrap().take() {
                meanwhile();
            }
            return Poll::Pending;
        }
        if self.breaks() {
            self.inputs = [TransportInput::SessionEnd { code: None }].into();
        }
        let input = self.inputs.pop_front().unwrap();
        self.is_over = matches!(input, TransportInput::SessionEnd { .. });
        Poll::Ready(Timed::new(self.runtime.now(), input))
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        if self.is_over {
            return;
        }
        match action.message {
            TransportAction::CreateUniStream { stream_id, .. } => self.create(stream_id, false),
            TransportAction::CreateBidiStream { stream_id, .. } => self.create(stream_id, true),
            TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } => {
                if let Some(sender) = self.senders.get_mut(&stream_id) {
                    sender.waiting.push_back((data, fin));
                }
            }
            TransportAction::ResetStream { stream_id, code } => {
                if let Some(sender) = self.senders.remove(&stream_id) {
                    sender.half.chunks.push(Chunk::Reset(code));
                }
            }
            TransportAction::StopSending { stream_id, code } => {
                if let Some(receiver) = self.receivers.get(&stream_id) {
                    receiver.half.stops.push(code);
                }
            }
            TransportAction::SetReadable { stream_id, enabled } => {
                if let Some(receiver) = self.receivers.get_mut(&stream_id) {
                    receiver.is_readable = enabled;
                }
            }
            TransportAction::SendDatagram(data) => self.outgoing.push(Incoming::Datagram(data)),
            TransportAction::CloseSession { code, .. } => {
                self.outgoing.push(Incoming::End(Some(code)));
                self.is_over = true;
            }
            _ => {} // This library knows no priorities.
        }
    }

    fn poll_closed(&mut self, _: &mut Context<'_>) -> Poll<()> {
        assert!(self.is_over || self.is_broken);
        Poll::Ready(())
    }

    fn error(&self) -> Option<TransportError> {
        self.is_broken.then(|| TransportError::new(CableIsCut))
    }
}

impl Drop for TestConnection {
    fn drop(&mut self) {
        self.outgoing.push(Incoming::End(None));
    }
}

/// Both ends of it are in this program.
#[derive(Debug)]
struct TestTransport {
    runtime: TestRuntime,
    /// Of the client and of the server.
    scripts: [Script; 2],
    connections: Queue<TestConnection>,
    /// For the clients.
    meanwhile: Hook,
}

impl TestTransport {
    fn new(runtime: &TestRuntime, scripts: [Script; 2]) -> Arc<Self> {
        Arc::new(Self {
            runtime: runtime.clone(),
            scripts,
            connections: Queue::default(),
            meanwhile: Hook::default(),
        })
    }
}

impl Transport for TestTransport {
    fn connect(
        &self,
        _remote: SocketAddr,
        uri: &MoQUri,
    ) -> Result<Box<dyn Connection>, TransportError> {
        // WebTransport needs all of it.
        assert_eq!(uri.to_string(), URI);
        let [mut client, server] = TestConnection::pair(&self.runtime, self.scripts.clone());
        client.meanwhile = self.meanwhile.clone();
        self.connections.push(server);
        Ok(Box::new(client))
    }

    fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<Option<Box<dyn Connection>>> {
        let connection = self.connections.poll_pop(cx);
        connection.map(|connection| Some(Box::new(connection) as _))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn close(&self) {}
}

// ---------------------------------------------------------------------------
// The tests

const OBJECTS: u64 = 5;
const SIZE: usize = 100_000;

fn track() -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["live"]), "video")
}

/// Until the client closes the session.
async fn serve(runtime: Arc<dyn Runtime>, transport: Arc<dyn Transport>) -> Result<(), Error> {
    let connection = transport.accept().await.unwrap();
    let session = MoQTSession::accept(runtime, connection, Config::default()).await?;
    while let Some(request) = session.next_request().await? {
        let Request::Subscribe(request) = request else {
            panic!("{request:?}");
        };
        let mut track = request.accept(SubscribeOk::default())?;
        let options = BeginSubgroupOptions::default();
        let begin = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options);
        let mut stream = begin.await?;
        for id in 0..OBJECTS {
            let header = ObjectHeader::new(0, id).with_subgroup(0);
            let payload = Bytes::from(vec![7; SIZE]);
            stream.object(header, payload).await?;
        }
        stream.end_of_subgroup()?;
        let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
        track.publish_done(done)?;
    }
    Ok(())
}

async fn receive(session: &MoQTSession) -> Result<(), Error> {
    let mut subscription = session.subscribe(SubscribeRequest::new(track())).await?;
    let (mut received, mut is_reset, mut done) = (0, false, None);
    while let Some(item) = subscription.next().await? {
        match item {
            TrackItem::ObjectPayload { payload, .. } => received += payload.len() as u64,
            TrackItem::Reset { .. } => is_reset = true,
            TrackItem::PublishDone(end) => {
                assert_eq!(done, None);
                done = Some(end.status_code);
            }
            _ => {}
        }
    }
    if done == Some(PublishDoneStatusCode::TRACK_ENDED) {
        assert!(is_reset || received == OBJECTS * SIZE as u64);
        return Ok(());
    }
    // The session says why.
    Err(session.next_event().await.unwrap_err())
}

async fn connect(
    runtime: Arc<dyn Runtime>,
    transport: &TestTransport,
    config: Config,
) -> Result<MoQTSession, Error> {
    let addr = ([192, 0, 2, 1], 443).into();
    MoQTSession::connect(runtime, transport, addr, URI, config).await
}

/// Runs a whole session. Returns what the client and the server say.
fn play(scripts: [Script; 2]) -> (Result<(), Error>, Result<(), Error>) {
    let runtime = TestRuntime::new();
    let shared: Arc<dyn Runtime> = Arc::new(runtime.clone());
    let transport = TestTransport::new(&runtime, scripts);
    let served = Arc::new(Slot::default());
    let (result, serve) = (served.clone(), serve(shared.clone(), transport.clone()));
    runtime.spawn(Box::pin(async move { result.set(serve.await) }));
    let results = runtime.block_on(async {
        let client = async {
            let session = connect(shared, &transport, Config::default());
            let session = session.await?;
            receive(&session).await?;
            session.close().await;
            Ok(())
        };
        let client = timeout(&runtime, ms(60_000), client).await;
        let server = timeout(&runtime, ms(60_000), served.get()).await;
        (client.expect("client"), server.expect("server"))
    });
    runtime.finish();
    results
}

#[rstest]
fn a_session_on_an_async_library(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let (client, server) = play(std::array::from_fn(|_| Script::new(version)));
    client.unwrap();
    server.unwrap();
}

/// Whenever it happens: everybody who waits hears of it, with the reason, and all tasks
/// end.
#[rstest]
fn a_connection_that_breaks(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(0, 1)] side: usize,
) {
    let mut errors = 0;
    for results in 0.. {
        let mut scripts = std::array::from_fn(|_| Script::new(version));
        scripts[side].breaks_after = Some(results);
        let (client, server) = play(scripts);
        let own = if side == 0 { client } else { server };
        let Err(error) = own else {
            break; // It lives longer than the session.
        };
        let Error::Transport(error) = error else {
            panic!("after {results}: {error:?}");
        };
        assert!(error.source().unwrap().is::<CableIsCut>());
        errors += 1;
    }
    assert!(errors > 20, "{errors}");
}

#[rstest]
#[case(None, true)]
#[case(Some(Version::Draft22), false)]
fn no_version_or_no_datagrams(#[case] version: Option<Version>, #[case] datagrams: bool) {
    let mut scripts = std::array::from_fn(|_| Script::new(Version::Draft22));
    scripts[1].connected = Connected::new(version, TransportType::Quic, datagrams);
    let (client, server) = play(scripts);
    let violation = SessionCloseErrorCode::PROTOCOL_VIOLATION;
    for (result, peer) in [(client, true), (server, false)] {
        let Err(Error::Closed { code, by_peer, .. }) = result else {
            panic!("{result:?}");
        };
        assert_eq!((code, by_peer), (violation, peer));
    }
}

/// Streams that nobody reads must leave some for the others.
#[rstest]
#[case(1_023, true)]
#[case(1_024, false)]
fn the_limit_for_unread_streams(#[case] max: usize, #[case] is_allowed: bool) {
    let runtime = TestRuntime::new();
    let scripts = std::array::from_fn(|_| Script::new(Version::Draft22));
    let transport = TestTransport::new(&runtime, scripts);
    let config =
        Config::default().with_settings(MoQSettings::default().with_max_unread_streams(max));
    let result = runtime.block_on(async {
        let session = connect(Arc::new(runtime.clone()), &transport, config);
        timeout(&runtime, ms(100), session).await
    });
    // There is no server, so one that is allowed waits.
    match result {
        None => assert!(is_allowed),
        Some(result) => {
            assert!(!is_allowed);
            assert!(matches!(result, Err(Error::Api(_))), "{result:?}");
        }
    }
}

/// The path of the URI is for the transport: it goes into the request of WebTransport.
#[test]
fn a_session_on_web_transport_has_no_path() {
    let runtime = TestRuntime::new();
    let (transport, client, server) = sessions(&runtime);
    let setup = server.peer_setup();
    assert_eq!((&setup.path, &setup.authority), (&None, &None));
    drop((transport, client, server));
    runtime.finish();
}

fn sessions(runtime: &TestRuntime) -> (Arc<TestTransport>, MoQTSession, MoQTSession) {
    let shared: Arc<dyn Runtime> = Arc::new(runtime.clone());
    let transport = TestTransport::new(
        runtime,
        std::array::from_fn(|_| Script::new(Version::Draft22)),
    );
    let accepted = Arc::new(Slot::default());
    let (result, same) = (accepted.clone(), transport.clone() as Arc<dyn Transport>);
    let inner = shared.clone();
    runtime.spawn(Box::pin(async move {
        let connection = same.accept().await.unwrap();
        result.set(MoQTSession::accept(inner, connection, Config::default()).await);
    }));
    let client = connect(shared, &transport, Config::default());
    let client = runtime.block_on(client).unwrap();
    let server = runtime.block_on(accepted.get()).unwrap();
    (transport, client, server)
}

/// The application has threads of its own. What one does while the driver is busy must
/// not wait for the next thing that happens.
#[test]
fn a_command_in_the_middle_of_a_round_is_not_forgotten() {
    let runtime = TestRuntime::new();
    let (transport, client, server) = sessions(&runtime);
    runtime.run_for(ms(1000));
    let session = client.clone();
    let asked = Arc::new(Slot::default());
    let same = asked.clone();
    *transport.meanwhile.0.lock().unwrap() = Some(Box::new(move || {
        // It does not wait for the answer.
        same.set(session.fetch(Fetch::new(track())).unwrap());
    }));
    runtime.block_on(async {
        // This wakes the driver.
        drop(client.clone());
        let request = timeout(&runtime, ms(100), server.next_request()).await;
        assert!(request.expect("it is forgotten").unwrap().is_some());
        drop(asked.get().await);
    });
    drop((transport, client, server));
    runtime.finish();
}
