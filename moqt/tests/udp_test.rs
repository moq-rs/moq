//! `UdpHandle` with real sockets and the real clock.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::poll_fn;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use moqt::proto::{
    BeginSubgroupOptions, Command, ControlMessage, DataStreamId, Event, FullTrackName, MoQSettings,
    ObjectHeader, RequestId, Setup, SubgroupIdFormat, SubscribeOk, SubscribeRequest, Timed,
    TrackData, TrackItem, TrackNamespace, Version,
};
use moqt::transport::quinn::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer,
};
use moqt::transport::quinn::{
    QuinnTransport, client_config, rustls, server_config, transport_config,
};
use moqt::{
    EcnCodepoint, MoQClient, MoQServer, Packet, Runtime, SessionId, TokioRuntime, UdpHandle,
    UdpOutput,
};
use sansio::Protocol;
use tokio::net::UdpSocket;

const LOCALHOST: &str = "127.0.0.1:0";

fn track(name: &'static str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["live"]), name)
}

/// What a track has.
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
        let made = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        Self {
            certificate: made.cert.into(),
            key: key.into(),
        }
    }

    fn server(&self) -> MoQServer<QuinnTransport> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![self.certificate.clone()], self.key.clone_key())
            .unwrap();
        let quic = server_config(tls, Version::ALL, transport_config()).unwrap();
        let settings = MoQSettings::default();
        let now = Instant::now();
        MoQServer::new(
            now,
            QuinnTransport::server(now, quic),
            Setup::default(),
            settings,
        )
        .unwrap()
    }

    fn client(&self, version: Version, remote: SocketAddr) -> MoQClient<QuinnTransport> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.certificate.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let quic = client_config(tls, &[version], transport_config()).unwrap();
        let (now, settings) = (Instant::now(), MoQSettings::default());
        let setup = Setup::default();
        let adapter = QuinnTransport::client(now, quic);
        MoQClient::new(now, adapter, remote, "localhost", setup, settings).unwrap()
    }
}

struct Publisher {
    track: Track,
    next: u64,
    next_at: Instant,
    /// Not taken by the session yet.
    items: VecDeque<TrackItem>,
}

/// Serves every subscription from its beginning, until `clients` sessions have
/// ended. Each object is a group.
async fn serve(mut handle: UdpHandle<MoQServer<QuinnTransport>>, tracks: &[Track], clients: usize) {
    let mut publishers: BTreeMap<(SessionId, RequestId), Publisher> = BTreeMap::new();
    let mut ended = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    while ended < clients {
        tokio::select! {
                   output = handle.next() => {
                       let UdpOutput::Event(event) = output.unwrap() else { panic!("data") };
                       let (session_id, event) = event.message;
                       match event {
                           Event::Control { request_id, message: ControlMessage::Subscribe(subscribe) } => {
                               let track = tracks.iter().find(|t| track(t.name) == subscribe.full_track_name);
                               let publisher = Publisher {
                                   track: *track.unwrap(),
                                   next: 0,
                                   next_at: Instant::now(),
                                   items: VecDeque::new(),
                               };
                               publishers.insert((session_id, request_id), publisher);
                               let message = ControlMessage::SubscribeOk(SubscribeOk::default());
                               let command = Command::Control { request_id, message };
                               let command = (session_id, command);
        handle.with(|server, now| server.handle_event(Timed::new(now, command))).unwrap();
                           }
                           Event::Closed { .. } => {
                               ended += 1;
                               publishers.retain(|(id, _), _| *id != session_id);
                           }
                           _ => {}
                       }
                   }
                   _ = tick.tick() => {}
               }
        let now = Instant::now();
        for (&(session_id, request_id), publisher) in &mut publishers {
            while publisher.next < publisher.track.count && publisher.next_at <= now {
                let data_stream_id = DataStreamId::new(publisher.next);
                let mut header = ObjectHeader::new(publisher.next, 0);
                header.subgroup = Some(0);
                let mut payload = BytesMut::from(&publisher.next.to_be_bytes()[..]);
                payload.put_bytes(7, publisher.track.size - 8);
                publisher.items.extend([
                    TrackItem::BeginSubgroup {
                        data_stream_id,
                        group: publisher.next,
                        subgroup: SubgroupIdFormat::Zero,
                        priority: None,
                        options: BeginSubgroupOptions::default(),
                    },
                    TrackItem::BeginObject {
                        data_stream_id,
                        header,
                        length: publisher.track.size as u64,
                        at: now,
                    },
                    TrackItem::ObjectPayload {
                        data_stream_id,
                        payload: payload.freeze(),
                    },
                    TrackItem::EndOfSubgroup { data_stream_id },
                ]);
                publisher.next += 1;
                publisher.next_at += publisher.track.interval;
            }
            while let Some(item) = publisher.items.front() {
                let data = TrackData::new(request_id, item.clone());
                let data = (session_id, data);
                if handle
                    .with(|server, now| server.handle_write(Timed::new(now, data)))
                    .is_err()
                {
                    break; // Too much waits. It comes again with the next tick.
                }
                publisher.items.pop_front();
            }
        }
    }
    handle.close().await.unwrap();
}

/// How long after the first object of its track each object has arrived, by track.
async fn subscribe(
    mut handle: UdpHandle<MoQClient<QuinnTransport>>,
    tracks: &[Track],
) -> HashMap<&'static str, Vec<Duration>> {
    let mut arrivals: HashMap<_, Vec<_>> = HashMap::new();
    let mut objects: HashMap<(RequestId, DataStreamId), BytesMut> = HashMap::new();
    let expected: u64 = tracks.iter().map(|track| track.count).sum();
    let start = Instant::now();
    while (arrivals.values().map(Vec::len).sum::<usize>() as u64) < expected {
        match handle.next().await.unwrap() {
            UdpOutput::Event(event) => match event.message {
                Event::Setup(_) => {
                    for (id, wanted) in (0..).zip(tracks) {
                        let mut subscribe = SubscribeRequest::new(track(wanted.name));
                        subscribe.params.priority = Some(wanted.priority);
                        let command = Command::Control {
                            request_id: RequestId::Local(id),
                            message: ControlMessage::Subscribe(subscribe),
                        };
                        handle
                            .with(|client, now| client.handle_event(Timed::new(now, command)))
                            .unwrap();
                    }
                }
                Event::Control { message, .. } => {
                    assert!(matches!(message, ControlMessage::SubscribeOk(_)));
                }
                other => panic!("{other:?}"),
            },
            UdpOutput::Data(data) => {
                let TrackData {
                    request_id, item, ..
                } = data.message;
                let RequestId::Local(index) = request_id else {
                    panic!("{request_id:?}");
                };
                let track = &tracks[usize::try_from(index).unwrap()];
                if let TrackItem::ObjectPayload {
                    data_stream_id,
                    payload,
                } = item
                {
                    let object = objects.entry((request_id, data_stream_id)).or_default();
                    object.extend_from_slice(&payload);
                    if object.len() == track.size {
                        let mut object = Bytes::from(std::mem::take(object));
                        let made = track.interval * u32::try_from(object.get_u64()).unwrap();
                        assert!(object.iter().all(|byte| *byte == 7));
                        let latency = start.elapsed().saturating_sub(made);
                        arrivals.entry(track.name).or_default().push(latency);
                    }
                }
            }
            _ => {}
        }
    }
    handle.close().await.unwrap();
    arrivals
}

#[tokio::test]
async fn several_clients_on_one_server() {
    let certificate = Certificate::new();
    let runtime = Arc::new(TokioRuntime::new());
    let local = LOCALHOST.parse().unwrap();
    let server = UdpHandle::bind(runtime, local, certificate.server()).unwrap();
    let remote = server.local_addr();
    let tracks = [Track {
        name: "large",
        priority: 128,
        interval: Duration::from_millis(10),
        size: 300_000,
        count: 10,
    }];
    let connect = |version| {
        let client = certificate.client(version, remote);
        UdpHandle::connect_to(Arc::new(TokioRuntime::new()), remote, client)
    };
    let clients = async {
        let a = connect(Version::Draft18).unwrap();
        let b = connect(Version::Draft22).unwrap();
        let c = connect(Version::Draft22).unwrap();
        let received = tokio::join!(
            subscribe(a, &tracks),
            subscribe(b, &tracks),
            subscribe(c, &tracks)
        );
        for arrivals in [received.0, received.1, received.2] {
            assert_eq!(arrivals["large"].len(), 10);
        }
    };
    let test = async { tokio::join!(serve(server, &tracks, 3), clients) };
    let result = tokio::time::timeout(Duration::from_secs(20), test).await;
    result.expect("too slow");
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
    let runtime = Arc::new(TokioRuntime::new());
    let local = LOCALHOST.parse().unwrap();
    let server = UdpHandle::bind(runtime, local, certificate.server()).unwrap();
    let address = server.local_addr();
    let line = UdpSocket::bind(LOCALHOST).await.unwrap();
    let remote = line.local_addr().unwrap();
    // 4 Mbit/s, and the video alone has 6.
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
    let tracks = [video, audio];
    let client = certificate.client(Version::Draft22, remote);
    let client = UdpHandle::connect_to(Arc::new(TokioRuntime::new()), remote, client).unwrap();
    let test = async { tokio::join!(serve(server, &tracks, 1), subscribe(client, &tracks)).1 };
    let arrivals = tokio::select! {
        arrivals = tokio::time::timeout(Duration::from_secs(20), test) => arrivals.expect("too slow"),
        () = line => unreachable!(),
    };
    let percentile = |name, percent: usize| {
        let mut latencies = arrivals[name].clone();
        latencies.sort();
        latencies[(latencies.len() - 1) * percent / 100]
    };
    for name in ["audio", "video"] {
        let [a, b, c] = [50, 95, 100].map(|percent| percentile(name, percent));
        println!("{name}: p50 {a:?} p95 {b:?} max {c:?}");
    }
    // Wide limits: the machine may be busy.
    assert!(percentile("audio", 50) < Duration::from_millis(400));
    assert!(percentile("video", 50) > 2 * percentile("audio", 50));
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
