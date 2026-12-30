//! The chat, between peers that talk directly to each other, and as programs.

#[allow(dead_code)]
#[path = "../examples/chat/chat.rs"]
mod chat;

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as sync;
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqr::{ForwarderSettings, MoQSubscriptionForwarder};
use moqt::proto::{
    BeginSubgroupOptions, DataStreamId, FullTrackName, MoQSettings, ObjectHeader, PublishDone,
    PublishDoneStatusCode, PublishNamespace, PublishNamespaceOk, ReceivedItem, RequestId,
    ResetStreamErrorCode, SessionCloseErrorCode, Setup, SubgroupIdFormat, SubscribeNamespace,
    SubscribeNamespaceOk, SubscribeRequest, TrackConsumer, TrackItem, TrackNamespace, Version,
};
use moqt::transport::quic::quinn::rustls::pki_types::pem::PemObject;
use moqt::transport::quic::quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use moqt::transport::quic::quinn::rustls::{self, RootCertStore};
use moqt::transport::quic::quinn::{
    QuinnTransport, client_config, server_config, transport_config,
};
use moqt::transport::web_transport::quinn::{self as web_transport, QuinnWebTransport};
use moqt::{Config, Error, MoQSession, MoQUri, Request, Runtime, Transport, default_runtime};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use chat::forwarder::Forwarder;
use chat::{Chat, ChatEvent, Person};

const TIMEOUT: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------------------
// Sessions over a real socket

struct Server {
    transport: QuinnTransport,
    certificate: CertificateDer<'static>,
}

fn runtime() -> Arc<dyn Runtime> {
    let _ = env_logger::try_init();
    default_runtime().unwrap()
}

fn client_tls(certificate: CertificateDer<'static>) -> rustls::ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.add(certificate).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

impl Server {
    fn new() -> Self {
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
        let certificate = made.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key.into())
            .unwrap();
        let local = "127.0.0.1:0".parse().unwrap();
        let quic = server_config(tls, Version::ALL, transport_config()).unwrap();
        Self {
            transport: QuinnTransport::server(runtime(), local, quic).unwrap(),
            certificate,
        }
    }

    /// The sessions of a client and of the server.
    async fn sessions(&self, version: Version, is_slow: bool) -> (MoQSession, MoQSession) {
        // What nobody has read yet waits in three places.
        let mut settings = MoQSettings::default();
        let mut quic_settings = transport_config();
        if is_slow {
            settings.buffering_thresholds.per_session_receive = 100_000;
            settings.buffering_thresholds.per_session_send = 100_000;
            quic_settings.receive_window(100_000_u32.into());
        }
        let config = Config::new(Setup::default(), settings);
        let tls = client_tls(self.certificate.clone());
        let quic = client_config(tls, &[version], quic_settings).unwrap();
        let local = "127.0.0.1:0".parse().unwrap();
        let transport = QuinnTransport::client(runtime(), local, quic).unwrap();
        let address = self.transport.local_addr().unwrap();
        let uri = format!("moqt://{address}");
        let accept = async {
            let connection = self.transport.accept().await.unwrap();
            MoQSession::accept(runtime(), connection, config.clone()).await
        };
        let connect = MoQSession::connect(runtime(), &transport, address, &uri, config.clone());
        let (client, server) = tokio::join!(connect, accept);
        (client.unwrap(), server.unwrap())
    }

    async fn pair(&self, version: Version) -> (MoQSession, MoQSession) {
        self.sessions(version, false).await
    }
}

async fn in_time<T>(test: impl Future<Output = T>) -> T {
    timeout(TIMEOUT, test).await.expect("this takes too long")
}

/// Both drafts, one after the other.
async fn with_versions(test: impl AsyncFn(Version)) {
    for version in [Version::Draft18, Version::Draft22] {
        in_time(test(version)).await;
    }
}

// ---------------------------------------------------------------------------
// The chat

struct Participant {
    chat: Chat,
    events: mpsc::Receiver<ChatEvent>,
    sessions: Vec<JoinHandle<Result<(), Error>>>,
}

fn person(user: &str) -> Person {
    Person::new(user, "laptop")
}

fn joined(user: &str) -> ChatEvent {
    ChatEvent::Joined(person(user))
}

fn left(user: &str) -> ChatEvent {
    ChatEvent::Left(person(user))
}

fn said(user: &str, text: &str) -> ChatEvent {
    ChatEvent::Said(person(user), text.to_owned())
}

impl Participant {
    fn new(user: &str) -> Self {
        Self::since(user, 1)
    }

    fn since(user: &str, since: u64) -> Self {
        let (sender, events) = mpsc::channel(16);
        Self {
            chat: Chat::since(since, "room", user, "laptop", sender),
            events,
            sessions: Vec::new(),
        }
    }

    fn join(&mut self, session: MoQSession) {
        let chat = self.chat.clone();
        let run = async move { chat.run(session).await };
        self.sessions.push(tokio::spawn(run));
    }

    async fn next(&mut self) -> ChatEvent {
        self.events.recv().await.unwrap()
    }

    /// So many, in the order of their names, because nobody knows who is first.
    async fn some(&mut self, count: usize) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        for _ in 0..count {
            events.push(self.next().await);
        }
        events.sort_by_key(|event| format!("{event:?}"));
        events
    }

    async fn is_heard_by(&self, count: usize) {
        while self.chat.listeners() != count {
            sleep(Duration::from_millis(2)).await;
        }
    }

    /// All sessions have ended well.
    async fn ended(&mut self) {
        for session in self.sessions.drain(..) {
            session.await.unwrap().unwrap();
        }
    }
}

/// Without a relay: both sides ask, and both sides answer.
#[tokio::test]
async fn two_peers_talk_directly() {
    with_versions(async |version| {
        let server = Server::new();
        let (client, accepted) = server.pair(version).await;
        let (mut alice, mut bob) = (Participant::new("alice"), Participant::new("bob"));
        alice.join(accepted);
        bob.join(client);
        assert_eq!(alice.next().await, joined("bob"));
        assert_eq!(bob.next().await, joined("alice"));
        alice.is_heard_by(1).await;
        bob.is_heard_by(1).await;

        alice.chat.say("hello bob").unwrap();
        assert_eq!(bob.next().await, said("alice", "hello bob"));
        // It is for a terminal, so it cannot have commands for it.
        bob.chat.say("hello\u{1b}[2J \u{e4}lice").unwrap();
        assert_eq!(alice.next().await, said("bob", "hello[2J \u{e4}lice"));

        // The last words arrive before the end.
        bob.chat.say("bye").unwrap();
        bob.chat.leave().unwrap();
        assert_eq!(alice.next().await, said("bob", "bye"));
        assert_eq!(alice.next().await, left("bob"));
        bob.ended().await;
        alice.ended().await;
        assert_eq!(alice.chat.listeners(), 0);
        assert!(bob.chat.say("too late").is_err());
    })
    .await;
}

/// Each one has a session with each other one, and one track for all of them.
#[tokio::test]
async fn three_peers_without_a_relay() {
    with_versions(async |version| {
        let names = ["alice", "bob", "carol"];
        let mut peers = names.map(Participant::new);
        for (one, other) in [(0, 1), (0, 2), (1, 2)] {
            let (client, accepted) = Server::new().pair(version).await;
            peers[one].join(accepted);
            peers[other].join(client);
        }
        for (index, peer) in peers.iter_mut().enumerate() {
            let others = names.iter().enumerate().filter(|(i, _)| *i != index);
            let expected: Vec<_> = others.map(|(_, name)| joined(name)).collect();
            assert_eq!(peer.some(2).await, expected);
            peer.is_heard_by(2).await;
        }
        for (speaker, name) in names.iter().enumerate() {
            for line in 0..5 {
                peers[speaker].chat.say(&line.to_string()).unwrap();
            }
            for (listener, peer) in peers.iter_mut().enumerate() {
                if listener != speaker {
                    // Each line is a stream, so they may overtake each other.
                    let expected = (0..5).map(|line| said(name, &line.to_string()));
                    assert_eq!(peer.some(5).await, expected.collect::<Vec<_>>());
                }
            }
        }
        // The other two go on.
        peers[0].chat.leave().unwrap();
        peers[0].ended().await;
        assert_eq!(peers[1].next().await, left("alice"));
        assert_eq!(peers[2].next().await, left("alice"));
        peers[1].is_heard_by(1).await;
        peers[1].chat.say("we two").unwrap();
        assert_eq!(peers[2].next().await, said("bob", "we two"));
    })
    .await;
}

fn namespace(fields: &[&str]) -> TrackNamespace {
    TrackNamespace::new(fields.iter().map(|field| (*field).to_owned()))
}

fn alice_since(since: &str) -> TrackNamespace {
    namespace(&["moq-chat", "room", "alice", "laptop", since])
}

/// The peer is a relay here, that says what a relay may say.
#[tokio::test]
async fn only_the_latest_of_each_device_counts() {
    with_versions(async |version| {
        let server = Server::new();
        let (client, relay) = server.pair(version).await;
        let mut bob = Participant::new("bob");
        bob.join(client);
        let (mut reports, mut published) = (None, None);
        while reports.is_none() || published.is_none() {
            match relay.next_request().await.unwrap().unwrap() {
                Request::SubscribeNamespace(request) => {
                    assert_eq!(
                        request.track_namespace_prefix,
                        namespace(&["moq-chat", "room"])
                    );
                    reports = Some(request.accept(SubscribeNamespaceOk::default()).unwrap());
                }
                Request::PublishNamespace(request) => {
                    let ours = ["moq-chat", "room", "bob", "laptop", "1"];
                    assert_eq!(request.track_namespace, namespace(&ours));
                    published = Some(request.accept(PublishNamespaceOk::default()).unwrap());
                }
                request => panic!("{request:?}"),
            }
        }
        let mut reports = reports.unwrap();
        // None of these is somebody to listen to: bob, no time, and too long.
        for fields in [
            &["moq-chat", "room", "bob", "laptop", "1"][..],
            &["moq-chat", "room", "alice", "laptop", "today"],
            &["moq-chat", "room", "alice", "laptop", "1", "2"],
        ] {
            reports.namespace(&namespace(fields)).unwrap();
        }
        // The same in both ways, and an older one.
        reports.namespace(&alice_since("5")).unwrap();
        let same = PublishNamespace::new(alice_since("5"));
        let same = relay.publish_namespace(same).await.unwrap();
        reports.namespace(&alice_since("3")).unwrap();
        let next = async || match relay.next_request().await.unwrap().unwrap() {
            Request::Subscribe(request) => request,
            request => panic!("{request:?}"),
        };
        let first = next().await;
        assert_eq!(
            first.full_track_name,
            FullTrackName::new(alice_since("5"), "chat")
        );
        let mut first = first.accept(Default::default()).unwrap();
        assert_eq!(bob.next().await, joined("alice"));
        // She comes again.
        reports.namespace(&alice_since("7")).unwrap();
        let second = next().await;
        assert_eq!(
            second.full_track_name,
            FullTrackName::new(alice_since("7"), "chat")
        );
        assert!(
            first.next_update().await.unwrap().is_none(),
            "nobody reads the old one"
        );
        drop(second);
        drop(same);

        // What is not of this chat.
        let other = PublishNamespace::new(namespace(&["moq-date"]));
        assert!(matches!(
            relay.publish_namespace(other).await,
            Err(Error::Request(_))
        ));
        let other = SubscribeRequest::new(FullTrackName::new(alice_since("5"), "chat"));
        assert!(matches!(
            relay.subscribe(other).await,
            Err(Error::Request(_))
        ));
        // Who asks for another chat is not told of ours.
        let other = SubscribeNamespace::new(namespace(&["moq-chat", "hall"]));
        let mut other = relay.subscribe_namespace(other).await.unwrap();
        assert!(
            timeout(Duration::from_millis(50), other.next())
                .await
                .is_err()
        );
        bob.chat.leave().unwrap();
        relay.close().await;
        for session in bob.sessions {
            let _ = session.await.unwrap();
        }
    })
    .await;
}

// ---------------------------------------------------------------------------
// The forwarder with its tasks

fn big_object(forwarder: &Forwarder, group: u64) {
    let data_stream_id = DataStreamId::new(group);
    let mut options = BeginSubgroupOptions::default();
    options.begins_with_first_object = true;
    forwarder.with(|forwarder, now| {
        let mut source = forwarder.at(now);
        let id = RequestId::Local(0);
        source
            .consume(
                id,
                TrackItem::BeginSubgroup {
                    data_stream_id,
                    group,
                    subgroup: SubgroupIdFormat::Zero,
                    priority: None,
                    options,
                },
            )
            .unwrap();
        let payload = Bytes::from(vec![group as u8; 50_000]);
        let mut header = ObjectHeader::new(group, 0);
        header.subgroup = Some(0);
        source
            .object(id, data_stream_id, header, payload, now)
            .unwrap();
        source.end_of_subgroup(id, data_stream_id).unwrap();
    });
}

/// One subscriber reads, and one does not. The first one gets everything, and the second one costs
/// a limited amount of memory, and gets the newest objects when it reads again.
#[tokio::test]
async fn a_slow_subscriber_does_not_hold_up_the_others() {
    const GROUPS: u64 = 200;
    const MAX_BYTES: usize = 500_000;
    with_versions(async |version| {
        let name = FullTrackName::new(namespace(&["live"]), "video");
        let mut settings = ForwarderSettings::default();
        settings.max_bytes = MAX_BYTES;
        let forwarder = MoQSubscriptionForwarder::new(name.clone()).with_settings(settings);
        let forwarder = Forwarder::new(forwarder);
        let server = Server::new();
        let mut subscriptions = Vec::new();
        for is_slow in [false, true] {
            let (client, accepted) = server.sessions(version, is_slow).await;
            let track = forwarder.clone();
            let serve = tokio::spawn(async move {
                let Some(Request::Subscribe(request)) = accepted.next_request().await? else {
                    panic!("not a SUBSCRIBE");
                };
                track.serve(request).await?;
                // Until everything has arrived.
                accepted.next_request().await.map(|_| ())
            });
            let request = SubscribeRequest::new(name.clone());
            let subscription = client.subscribe(request).await.unwrap();
            subscriptions.push((client, subscription, serve));
        }
        let (slow_client, mut slow, slow_serve) = subscriptions.pop().unwrap();
        let (fast_client, mut fast, fast_serve) = subscriptions.pop().unwrap();
        for group in 0..GROUPS {
            big_object(&forwarder, group);
            loop {
                match fast.next_object().await.unwrap().unwrap() {
                    ReceivedItem::Object(object) => {
                        assert_eq!(object.header.group, group);
                        assert_eq!(object.payload.len(), 50_000);
                        break;
                    }
                    ReceivedItem::Other(TrackItem::Reset { .. }) => panic!("it was fast enough"),
                    _ => {}
                }
            }
            assert!(forwarder.with(|forwarder, _| forwarder.buffered_bytes()) <= MAX_BYTES);
        }
        let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
        let done = TrackItem::PublishDone(done);
        forwarder
            .with(|forwarder, now| forwarder.at(now).consume(RequestId::Local(0), done))
            .unwrap();
        let (mut groups, mut too_far_behind) = (Vec::new(), 0);
        while let Some(item) = slow.next_object().await.unwrap() {
            match item {
                ReceivedItem::Object(object) => groups.push(object.header.group),
                ReceivedItem::Other(TrackItem::Reset { code, .. }) => {
                    assert_eq!(code, ResetStreamErrorCode::TOO_FAR_BEHIND);
                    too_far_behind += 1;
                }
                _ => {}
            }
        }
        groups.sort_unstable();
        assert!(groups.len() < GROUPS as usize / 2, "{groups:?}");
        assert_eq!(
            groups.last(),
            Some(&(GROUPS - 1)),
            "{too_far_behind} resets"
        );
        while fast.next_object().await.unwrap().is_some() {}
        for (client, serve) in [(slow_client, slow_serve), (fast_client, fast_serve)] {
            client.close().await;
            serve.await.unwrap().unwrap();
        }
        assert!(forwarder.with(|forwarder, _| forwarder.is_empty()));
    })
    .await;
}

// ---------------------------------------------------------------------------
// The programs

/// Its lines come from both outputs. It never outlives its test.
struct Program {
    child: Child,
    input: ChildStdin,
    lines: sync::Receiver<String>,
    /// What nobody has waited for yet.
    unread: Vec<String>,
}

impl Program {
    /// Somebody who chats.
    fn start(user: &str, args: &[&str]) -> Self {
        let user = ["--chat-id", "room", "--username", user];
        Self::run("chat_client", &[&user, args].concat())
    }

    fn run(name: &str, args: &[&str]) -> Self {
        let test = std::env::current_exe().unwrap();
        let file = format!("examples/{name}{}", std::env::consts::EXE_SUFFIX);
        let mut programs = test.ancestors().map(|folder| folder.join(&file));
        let program = programs.find(|program| program.exists());
        let mut child = Command::new(program.expect("run `cargo build --examples` first"))
            .args(args)
            .env("RUST_LOG", "info")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (sender, lines) = sync::channel();
        let outputs: [Box<dyn std::io::Read + Send>; 2] = [
            Box::new(child.stdout.take().unwrap()),
            Box::new(child.stderr.take().unwrap()),
        ];
        for output in outputs {
            let sender = sender.clone();
            std::thread::spawn(move || {
                let lines = BufReader::new(output).lines().map_while(Result::ok);
                lines.for_each(|line| drop(sender.send(line)));
            });
        }
        let input = child.stdin.take().unwrap();
        Self {
            child,
            input,
            lines,
            unread: Vec::new(),
        }
    }

    /// The first line with the text that no other call has returned. The order of different lines
    /// does not matter: it depends on how fast the programs are.
    fn wait_for(&mut self, text: &str) -> String {
        if let Some(index) = self.unread.iter().position(|line| line.contains(text)) {
            return self.unread.remove(index);
        }
        loop {
            let Ok(line) = self.lines.recv_timeout(TIMEOUT) else {
                panic!("it does not say {text:?}, but {:#?}", self.unread);
            };
            if line.contains(text) {
                return line;
            }
            self.unread.push(line);
        }
    }

    /// Where it listens.
    fn address(&mut self) -> String {
        let line = self.wait_for("listening on ");
        let address = line.rsplit(' ').next().unwrap();
        let address: SocketAddr = address.parse().unwrap();
        format!("moqt://{address}")
    }

    fn say(&mut self, line: &str) {
        writeln!(self.input, "{line}").unwrap();
    }

    /// Until it ends by itself.
    fn end(&mut self) -> ExitStatus {
        let end = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < end, "it does not end");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn succeed(mut self) {
        assert!(self.end().success());
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Pem(PathBuf, PathBuf);

impl Pem {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let (id, next) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let cert = folder.join(format!("chat-{id}-{next}.cert.pem"));
        let key = folder.join(format!("chat-{id}-{next}.key.pem"));
        std::fs::write(&cert, made.cert.pem()).unwrap();
        std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
        Self(cert, key)
    }
}

impl Drop for Pem {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(&self.1);
    }
}

#[test]
fn three_programs_chat() {
    let pem = Pem::new();
    let (cert, key) = (pem.0.to_str().unwrap(), pem.1.to_str().unwrap());
    let listen = ["--listen", "127.0.0.1:0", "--cert", cert, "--key", key];
    let mut alice = Program::start("alice", &listen);
    let to_alice = alice.address();
    let args = ["--ca", cert, "--versions", "18", "--connect-url", &to_alice];
    let mut bob = Program::start("bob", &[&args[..], &listen].concat());
    let to_bob = bob.address();
    let both = format!("{to_alice},{to_bob}");
    let mut carol = Program::start("carol", &["--ca", cert, "--connect-url", &both]);
    for program in [&mut alice, &mut bob, &mut carol] {
        program.wait_for("a subscriber has come");
        program.wait_for("a subscriber has come");
    }
    alice.say("hello");
    bob.wait_for("alice: hello");
    carol.wait_for("alice: hello");
    carol.say("hi");
    alice.wait_for("carol: hi");
    bob.wait_for("carol: hi");
    carol.say("bye");
    carol.say("/leave");
    alice.wait_for("carol: bye");
    alice.wait_for("* carol (12345) has left");
    bob.wait_for("* carol (12345) has left");
    carol.succeed();
    alice.say("/leave");
    alice.succeed();
    bob.wait_for("* alice (12345) has left");
    // Those of carol and alice. Until then, they may still be listeners.
    bob.wait_for("a session has ended");
    bob.wait_for("a session has ended");
    bob.say("anybody?");
    bob.wait_for("* nobody hears you");
    bob.say("/leave");
    bob.succeed();
}

/// `moq_relay_server`, and where it is.
fn relay(pem: &Pem, args: &[&str]) -> (Program, String) {
    let (cert, key) = (pem.0.to_str().unwrap(), pem.1.to_str().unwrap());
    let listen = ["--listen", "127.0.0.1:0", "--cert", cert, "--key", key];
    let mut relay = Program::run("moq_relay_server", &[&listen, args].concat());
    let address = relay.address();
    (relay, address + "/moq-relay")
}

/// Alice speaks draft 18, bob draft 22, and carol chooses. Each of them only knows the relay.
#[test]
fn three_programs_chat_through_the_relay() {
    let pem = Pem::new();
    let (mut relay, uri) = relay(&pem, &[]);
    let args = ["--ca", pem.0.to_str().unwrap(), "--connect-url", &uri];
    let with = |versions| [&args[..], &["--versions", versions]].concat();
    let mut alice = Program::start("alice", &with("18"));
    alice.wait_for("connected with Draft18");
    let mut bob = Program::start("bob", &with("22"));
    let mut carol = Program::start("carol", &with("18,22"));
    let names = ["alice", "bob", "carol"];
    for (index, program) in [&mut alice, &mut bob, &mut carol].into_iter().enumerate() {
        for name in names.iter().filter(|name| **name != names[index]) {
            program.wait_for(&format!("* {name} (12345) is here"));
        }
    }
    // Now everybody has subscribed at the relay, which subscribes once for all of them.
    for program in [&mut alice, &mut bob, &mut carol] {
        program.wait_for("a subscriber has come");
    }
    for line in 0..5 {
        alice.say(&format!("line {line}"));
    }
    for line in 0..5 {
        bob.wait_for(&format!("alice: line {line}"));
        carol.wait_for(&format!("alice: line {line}"));
    }
    bob.say("hello from 22");
    alice.wait_for("bob: hello from 22");
    carol.wait_for("bob: hello from 22");
    carol.say("bye");
    carol.say("/leave");
    alice.wait_for("carol: bye");
    alice.wait_for("* carol (12345) has left");
    bob.wait_for("carol: bye");
    bob.wait_for("* carol (12345) has left");
    carol.succeed();
    alice.say("/leave");
    alice.succeed();
    bob.wait_for("* alice (12345) has left");
    bob.say("/leave");
    bob.succeed();
    for _ in 0..3 {
        relay.wait_for("a session has ended: Ok(())");
    }
}

/// The date server publishes to the relay, and four clients read it there.
#[test]
fn the_relay_tells_the_time() {
    let pem = Pem::new();
    let cert = pem.0.to_str().unwrap();
    for (version, scheme) in [("18", "moqt"), ("22", "https")] {
        let (mut relay, uri) = relay(&pem, &[]);
        let web = uri.replace("moqt://", "https://");
        let relay_url = uri.replace("moqt://", &format!("{scheme}://"));
        let args = [
            "--relay-url",
            &relay_url,
            "--ca",
            cert,
            "--versions",
            version,
        ];
        let _date = Program::run("moq_date_server", &args);
        relay.wait_for("a client with ");
        let args = ["--connect-url", &uri, "--ca", cert, "--objects", "2"];
        // The PUBLISH may come after the first of them, who asks again then.
        let first = std::iter::repeat_with(|| Program::run("moq_text_client", &args));
        let is_there = |mut client: Program| client.end().success();
        assert!(first.take(50).any(is_there));
        let versions = ["18", "22", "22,18"];
        let urls = [(&uri, "over QUIC"), (&web, "over WebTransport")];
        let clients = urls.map(|(url, transport)| {
            let args = ["--connect-url", url, "--ca", cert, "--objects", "2"];
            let clients = versions.map(|versions| {
                let args = [&args[..], &["--versions", versions]].concat();
                Program::run("moq_text_client", &args)
            });
            clients.map(|client| (client, transport))
        });
        for (mut client, transport) in clients.into_iter().flatten() {
            client.wait_for(transport);
            client.succeed();
        }
    }
}

#[test]
fn other_schemes_are_refused() {
    let args = ["--ca", "cert.pem", "--connect-url", "http://127.0.0.1"];
    let mut client = Program::run("moq_text_client", &args);
    client.wait_for("it has to begin with moqt:// or https://");
    assert!(!client.end().success());
}

#[test]
fn the_relay_has_only_one_endpoint() {
    let pem = Pem::new();
    let (mut relay, uri) = relay(&pem, &["--endpoint", "/chat"]);
    let args = ["--ca", pem.0.to_str().unwrap(), "--connect-url"];
    let mut lost = Program::start("alice", &[&args[..], &[&uri]].concat());
    // Whoever runs the relay can tell who that was.
    let line = relay.wait_for("nothing is at Some(\"/moq-relay\")");
    assert!(line.contains(" 127.0.0.1:"), "{line}");
    assert!(!lost.end().success());
    let uri = uri.replace("/moq-relay", "/chat");
    let mut alice = Program::start("alice", &[&args[..], &[&uri]].concat());
    alice.wait_for("connected with");
    alice.say("/leave");
    alice.succeed();
}

/// A session with a program at `uri`, over WebTransport or over native QUIC.
async fn session_with(pem: &Pem, uri: &str, is_web: bool) -> Result<MoQSession, Error> {
    let certificate = CertificateDer::from_pem_file(&pem.0).unwrap();
    let tls = client_tls(certificate);
    let address = uri.parse::<MoQUri>().unwrap();
    let address = format!("{}:{}", address.host(), address.port());
    let local = "127.0.0.1:0".parse().unwrap();
    let versions = Version::ALL;
    let transport: Box<dyn Transport> = if is_web {
        let quic = web_transport::client_config(tls, transport_config()).unwrap();
        Box::new(QuinnWebTransport::client(runtime(), local, quic, versions).unwrap())
    } else {
        let quic = client_config(tls, versions, transport_config()).unwrap();
        Box::new(QuinnTransport::client(runtime(), local, quic).unwrap())
    };
    let address = address.parse().unwrap();
    MoQSession::connect(runtime(), &*transport, address, uri, Config::default()).await
}

/// What the relay thinks of the session: it answers a request, or closes the session. The client may
/// learn of that at once.
async fn is_welcome(session: Result<MoQSession, Error>) -> bool {
    let request = SubscribeRequest::new(FullTrackName::new(TrackNamespace::new(["no"]), "track"));
    let result = match session {
        Ok(session) => session.subscribe(request).await,
        Err(error) => Err(error),
    };
    match result {
        Err(Error::Request(_)) => true,
        Err(Error::Closed { code, .. }) => {
            assert_eq!(code, SessionCloseErrorCode::INVALID_PATH);
            false
        }
        other => panic!("{other:?}"),
    }
}

/// Over HTTP/3 there is always a path, and over native QUIC there may be none.
#[tokio::test]
async fn the_root_needs_no_path() {
    let pem = Pem::new();
    for endpoint in ["/", ""] {
        let (_relay, uri) = relay(&pem, &["--endpoint", endpoint]);
        let uri = uri.strip_suffix("/moq-relay").unwrap();
        for is_web in [false, true] {
            for (path, is_there) in [("", true), ("/", true), ("/chat", false)] {
                let uri = format!("{uri}{path}");
                let session = in_time(session_with(&pem, &uri, is_web)).await;
                let result = in_time(is_welcome(session)).await;
                assert_eq!(
                    result, is_there,
                    "{uri} at {endpoint:?}, WebTransport: {is_web}"
                );
            }
        }
    }
}

#[test]
fn the_relay_has_room_for_so_many() {
    let pem = Pem::new();
    let (mut relay, uri) = relay(&pem, &["--max-connections", "1"]);
    let args = ["--ca", pem.0.to_str().unwrap(), "--connect-url", &uri];
    let mut alice = Program::start("alice", &args);
    alice.wait_for("connected with");
    let mut lost = Program::start("bob", &args);
    assert!(!lost.end().success());
    alice.say("/leave");
    alice.succeed();
    relay.wait_for("a session has ended");
    // Now there is room again.
    let mut carol = Program::start("carol", &args);
    carol.wait_for("connected with");
    carol.say("/leave");
    carol.succeed();
}

/// SIGUSR1, and then SIGINT or SIGTERM.
#[cfg(unix)]
#[test]
fn the_relay_goes_away() {
    let pem = Pem::new();
    for end in ["-INT", "-TERM"] {
        goes_away(&pem, end);
    }
}

#[cfg(unix)]
fn goes_away(pem: &Pem, end: &str) {
    let (mut relay, uri) = relay(pem, &[]);
    let args = ["--ca", pem.0.to_str().unwrap(), "--connect-url", &uri];
    let mut alice = Program::start("alice", &args);
    let mut bob = Program::start("bob", &args);
    alice.wait_for("* bob (12345) is here");
    bob.wait_for("* alice (12345) is here");
    let id = relay.child.id().to_string();
    let signal = |name: &str| {
        let status = Command::new("kill").args([name, id.as_str()]).status();
        assert!(status.unwrap().success());
    };
    signal("-USR1");
    relay.wait_for("GOAWAY to 2 sessions");
    signal(end);
    relay.succeed();
    alice.wait_for("* nobody is left");
    alice.succeed();
}
