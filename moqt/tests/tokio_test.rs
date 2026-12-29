//! Sessions on `tokio`, with real sockets and the real clock.

use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use moqt::proto::{
    BeginSubgroupOptions, FullTrackName, ObjectHeader, PublishDone, PublishDoneStatusCode,
    SubgroupIdFormat, SubscribeOk, SubscribeRequest, TrackItem, TrackNamespace, Version,
};
use moqt::transport::quinn::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer,
};
use moqt::transport::quinn::{
    QuinnTransport, client_config, rustls, server_config, transport_config,
};
use moqt::{
    Config, EcnCodepoint, Error, IncomingRequest, MoQSession, Packet, Request, Runtime,
    TokioRuntime, TrackPublisher, Transport,
};
use tokio::net::UdpSocket;
use tokio::time::{sleep_until, timeout};

const LOCALHOST: &str = "127.0.0.1:0";
const LIMIT: Duration = Duration::from_secs(20);

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(TokioRuntime::new())
}

fn full_track_name(name: &'static str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["live"]), name)
}

/// What a track has. Each object is a group.
#[derive(Debug, Clone, Copy)]
struct Track {
    name: &'static str,
    priority: u8,
    interval: Duration,
    size: usize,
    count: u64,
}

struct Certificate {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl Certificate {
    fn new() -> Self {
        let names = ["localhost", "127.0.0.1"].map(str::to_owned);
        let made = rcgen::generate_simple_self_signed(names).unwrap();
        let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        Self {
            certificate: made.cert.into(),
            key: key.into(),
        }
    }

    fn server(&self) -> Arc<QuinnTransport> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![self.certificate.clone()], self.key.clone_key())
            .unwrap();
        let quic = server_config(tls, Version::ALL, transport_config()).unwrap();
        let local = LOCALHOST.parse().unwrap();
        Arc::new(QuinnTransport::server(runtime(), local, quic).unwrap())
    }

    fn client(&self, version: Version) -> QuinnTransport {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.certificate.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let quic = client_config(tls, &[version], transport_config()).unwrap();
        let local = LOCALHOST.parse().unwrap();
        QuinnTransport::client(runtime(), local, quic).unwrap()
    }
}

/// Every session and every track has a task, until the transport is closed.
async fn serve(transport: Arc<QuinnTransport>, tracks: Vec<Track>) {
    while let Some(connection) = transport.accept().await {
        let tracks = tracks.clone();
        tokio::spawn(async move {
            let session = MoQSession::accept(runtime(), connection, Config::default()).await?;
            while let Some(request) = session.next_request().await? {
                if let Request::Subscribe(request) = request {
                    tokio::spawn(serve_track(request, tracks.clone()));
                }
            }
            Ok::<_, Error>(())
        });
    }
}

async fn serve_track(
    request: IncomingRequest<SubscribeRequest>,
    tracks: Vec<Track>,
) -> Result<(), Error> {
    let name = &request.full_track_name;
    let track = tracks.iter().find(|t| full_track_name(t.name) == *name);
    let track = *track.unwrap();
    let mut publisher = request.accept(SubscribeOk::default())?;
    let start = Instant::now();
    let mut objects = tokio::task::JoinSet::new();
    for group in 0..track.count {
        sleep_until((start + track.interval * u32::try_from(group).unwrap()).into()).await;
        let stream = begin(&mut publisher, group).await?;
        // A late one does not hold up the next one.
        objects.spawn(async move {
            let mut stream = stream;
            let mut header = ObjectHeader::new(group, 0);
            header.subgroup = Some(0);
            let mut payload = BytesMut::from(&group.to_be_bytes()[..]);
            payload.put_bytes(7, track.size - 8);
            stream.object(header, payload.freeze()).await?;
            stream.end_of_subgroup()
        });
    }
    while let Some(result) = objects.join_next().await {
        result.unwrap()?;
    }
    publisher.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))
}

async fn begin(track: &mut TrackPublisher, group: u64) -> Result<moqt::StreamPublisher, Error> {
    let options = BeginSubgroupOptions::default();
    track
        .begin_subgroup(group, SubgroupIdFormat::Zero, None, options)
        .await
}

/// How long after the first object of the track could be made each object has arrived.
async fn subscribe(session: MoQSession, track: Track) -> Result<Vec<Duration>, Error> {
    let start = Instant::now();
    let mut request = SubscribeRequest::new(full_track_name(track.name));
    request.params.priority = Some(track.priority);
    let mut subscription = session.subscribe(request).await?;
    let mut arrivals = Vec::new();
    let mut objects: HashMap<_, BytesMut> = HashMap::new();
    while let Some(item) = subscription.next().await? {
        if let TrackItem::ObjectPayload {
            data_stream_id,
            payload,
        } = item
        {
            let object = objects.entry(data_stream_id).or_default();
            object.extend_from_slice(&payload);
            if object.len() == track.size {
                let mut object = Bytes::from(std::mem::take(object));
                let made = track.interval * u32::try_from(object.get_u64()).unwrap();
                assert!(object.iter().all(|byte| *byte == 7));
                arrivals.push(start.elapsed().saturating_sub(made));
            }
        }
    }
    Ok(arrivals)
}

/// `client` has to live as long as the session needs new connections: not at all.
async fn connect(client: &QuinnTransport, remote: SocketAddr) -> Result<MoQSession, Error> {
    let uri = format!("moqt://{remote}");
    MoQSession::connect(runtime(), client, &uri, Config::default()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn several_clients_on_one_server() {
    let certificate = Certificate::new();
    let server = certificate.server();
    let track = Track {
        name: "large",
        priority: 128,
        interval: Duration::from_millis(10),
        size: 300_000,
        count: 10,
    };
    let serve = tokio::spawn(serve(server.clone(), vec![track]));
    let test = async {
        let mut clients = tokio::task::JoinSet::new();
        for version in [Version::Draft18, Version::Draft22, Version::Draft22] {
            let client = certificate.client(version);
            let remote = server.local_addr().unwrap();
            clients.spawn(async move {
                let session = connect(&client, remote).await?;
                assert_eq!(session.version(), version);
                let arrivals = subscribe(session.clone(), track).await?;
                session.close().await;
                Ok::<_, Error>(arrivals.len())
            });
        }
        while let Some(result) = clients.join_next().await {
            assert_eq!(result.unwrap().unwrap(), 10);
        }
        server.close();
        serve.await.unwrap();
    };
    timeout(LIMIT, test).await.expect("too slow");
}

/// Threads that do everything at the same time, and futures that are dropped at any
/// moment. In the end everything still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn futures_dropped_on_many_threads() {
    let certificate = Certificate::new();
    let server = certificate.server();
    let track = Track {
        name: "short",
        priority: 128,
        interval: Duration::from_micros(200),
        size: 5_000,
        count: 20,
    };
    let serve = tokio::spawn(serve(server.clone(), vec![track]));
    let client = Arc::new(certificate.client(Version::Draft22));
    let remote = server.local_addr().unwrap();
    let test = async {
        let mut clients = tokio::task::JoinSet::new();
        for number in 0..200_u64 {
            let client = client.clone();
            clients.spawn(async move {
                let whole = async {
                    let session = connect(&client, remote).await?;
                    let both = tokio::join!(
                        subscribe(session.clone(), track),
                        subscribe(session.clone(), track)
                    );
                    Ok::<_, Error>((both.0?, both.1?))
                };
                let _ = timeout(Duration::from_micros(number * 150), whole).await;
            });
        }
        while let Some(result) = clients.join_next().await {
            result.unwrap();
        }
        let session = connect(&client, remote).await.unwrap();
        let arrivals = subscribe(session.clone(), track).await.unwrap();
        assert_eq!(arrivals.len(), 20);
        session.close().await;
        server.close();
        serve.await.unwrap();
    };
    timeout(LIMIT, test).await.expect("too slow");
}

fn take_due(line: &mut VecDeque<(Instant, Vec<u8>)>) -> Option<(Instant, Vec<u8>)> {
    let is_due = line.front().is_some_and(|(at, _)| *at <= Instant::now());
    if is_due { line.pop_front() } else { None }
}

/// Passes packets on between one client and the server. Those to the client go
/// through a slow line with a short queue.
async fn slow_line(socket: UdpSocket, server: SocketAddr, bytes_per_second: u32, queue: Duration) {
    let mut client = None;
    let mut buffer = vec![0; 2048];
    let mut line: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    let mut free_at = Instant::now();
    loop {
        let next = line.front().map(|(at, _)| *at);
        let wake = next.unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        tokio::select! {
            received = socket.recv_from(&mut buffer) => {
                let (len, from) = received.unwrap();
                if from == server {
                    let now = Instant::now();
                    free_at = free_at.max(now);
                    if free_at - now < queue {
                        free_at += Duration::from_secs(1) * u32::try_from(len).unwrap() / bytes_per_second;
                        line.push_back((free_at, buffer[..len].to_vec()));
                    }
                } else {
                    client = Some(from);
                    socket.send_to(&buffer[..len], server).await.unwrap();
                }
            }
            () = tokio::time::sleep_until(wake.into()) => {}
        }
        while let Some((_, packet)) = take_due(&mut line) {
            let _ = socket.send_to(&packet, client.unwrap()).await;
        }
    }
}

/// PRI-1, PRI-3: as in the simulation, but with the clock and the sockets of the
/// operating system.
#[tokio::test]
async fn important_data_overtakes_the_rest_on_a_slow_line() {
    let certificate = Certificate::new();
    let server = certificate.server();
    let line = UdpSocket::bind(LOCALHOST).await.unwrap();
    let remote = line.local_addr().unwrap();
    // 4 Mbit/s, and the video alone has 6.
    let address = server.local_addr().unwrap();
    let line = slow_line(line, address, 500_000, Duration::from_millis(100));
    let video = Track {
        name: "video",
        priority: 200,
        interval: Duration::from_millis(40),
        size: 30_000,
        count: 75,
    };
    let audio = Track {
        name: "audio",
        priority: 10,
        interval: Duration::from_millis(20),
        size: 160,
        count: 150,
    };
    tokio::spawn(serve(server.clone(), vec![video, audio]));
    let client = certificate.client(Version::Draft22);
    let test = async {
        let session = connect(&client, remote).await.unwrap();
        tokio::try_join!(
            subscribe(session.clone(), video),
            subscribe(session.clone(), audio)
        )
    };
    let arrivals = tokio::select! {
        arrivals = timeout(LIMIT, test) => arrivals.expect("too slow"),
        () = line => unreachable!(),
    };
    let (mut video, mut audio) = arrivals.unwrap();
    let mut percentiles = |name| {
        let latencies = if name == "video" {
            &mut video
        } else {
            &mut audio
        };
        latencies.sort();
        let [a, b, c] =
            [50, 95, 100].map(|percent| latencies[(latencies.len() - 1) * percent / 100]);
        println!("{name}: p50 {a:?} p95 {b:?} max {c:?}");
        a
    };
    // Wide limits: the machine may be busy.
    let (video, audio) = (percentiles("video"), percentiles("audio"));
    assert!(audio < Duration::from_millis(400));
    assert!(video > 2 * audio);
}

/// By its name. Not every system has the same addresses for it.
#[tokio::test]
async fn the_name_of_a_host() {
    let addresses = runtime().resolve_host("localhost", 4433).await.unwrap();
    assert!(!addresses.is_empty());
    for address in addresses {
        assert!(address.ip().is_loopback() && address.port() == 4433);
    }
}

/// What `tokio` alone does not do.
#[tokio::test]
async fn the_socket_knows_ecn_and_our_own_address() {
    let runtime = TokioRuntime::new();
    let socket = |address: &str| {
        let socket = std::net::UdpSocket::bind(address).unwrap();
        runtime.wrap_udp_socket(socket).unwrap()
    };
    let mut receiver = socket("0.0.0.0:0");
    let mut sender = socket(LOCALHOST);
    let remote = (Ipv4Addr::LOCALHOST, receiver.local_addr().unwrap().port()).into();
    // Windows leaves the last one to routers.
    let codepoints = [EcnCodepoint::Ect0, EcnCodepoint::Ect1, EcnCodepoint::Ce];
    let codepoint = |index| codepoints[index % if cfg!(windows) { 2 } else { 3 }];
    // Not all of the same size, or the system could join them.
    let sizes: Vec<usize> = (0..50).map(|index| 100 + index % 7 * 200).collect();
    let mut received = Vec::new();
    for (index, size) in sizes.iter().enumerate() {
        let mut packet = Packet::new(remote, vec![index as u8; *size]);
        packet.ecn = Some(codepoint(index));
        poll_fn(|cx| sender.poll_send(cx, &packet)).await.unwrap();
    }
    while received.len() < sizes.len() {
        let receive = poll_fn(|cx| receiver.poll_recv(cx, &mut received));
        let receive = tokio::time::timeout(Duration::from_secs(5), receive);
        receive.await.expect("a packet is missing").unwrap();
    }
    for (index, (packet, size)) in received.iter().zip(sizes).enumerate() {
        assert_eq!(packet.contents, vec![index as u8; size]);
        assert_eq!(packet.remote, sender.local_addr().unwrap());
        assert_eq!(packet.local_ip, Some(Ipv4Addr::LOCALHOST.into()));
        assert_eq!(packet.ecn, Some(codepoint(index)));
    }
}
