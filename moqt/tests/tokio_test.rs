//! Sessions on `tokio`, with real sockets and the real clock.

#[macro_use]
#[path = "common/sockets.rs"]
mod sockets;
#[path = "common/stock.rs"]
mod stock;

use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::io::IoSliceMut;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use moqt::mode::Endpoint;
use moqt::proto::Version;
use moqt::proto::code::{PublishDoneStatusCode, SessionCloseErrorCode};
use moqt::proto::filter::LocationFilter;
use moqt::proto::message::{Fetch, PublishDone, SubscribeOk, SubscribeRequest, TrackStatus};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqt::proto::parameter::{FetchParameters, SubscribeParameters};
use moqt::proto::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqt::udp::{EcnCodepoint, RecvMeta, Transmit};
use moqt::{
    Config, Error, IncomingRequest, MoQTSession, Request, Runtime, TokioRuntime, TrackPublisher,
    Transport,
};
use tokio::net::UdpSocket;
use tokio::time::{sleep_until, timeout};

use sockets::{Certificate, Kind, LOCALHOST};
use stock::{Collector, Stock, collect, from_the_past};

const LIMIT: Duration = Duration::from_secs(20);

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(TokioRuntime)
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

/// Every session and every track has a task, until the transport is closed.
async fn serve(transport: Arc<dyn Transport>, tracks: Vec<Track>) {
    while let Some(connection) = poll_fn(|cx| transport.poll_accept(cx)).await {
        let tracks = tracks.clone();
        tokio::spawn(async move {
            let session = MoQTSession::accept(runtime(), connection, Config::default()).await?;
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
            let header = ObjectHeader::new(group, 0).with_subgroup(0);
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
async fn subscribe(session: MoQTSession, track: Track) -> Result<Vec<Duration>, Error> {
    let start = Instant::now();
    let request = SubscribeRequest::new(full_track_name(track.name))
        .with_params(SubscribeParameters::default().with_priority(track.priority));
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
async fn connect(client: &dyn Transport, remote: SocketAddr) -> Result<MoQTSession, Error> {
    let uri = format!("moqt://{remote}");
    MoQTSession::connect(runtime(), client, remote, &uri, Config::default()).await
}

on_all_transports! {
    several_clients_on_one_server,
    futures_dropped_on_many_threads,
    late_subscribers_miss_nothing,
    each_side_knows_the_address_of_the_other,
    objects_that_were_published_before,
    important_data_overtakes_the_rest_on_a_slow_line,
    the_name_of_a_host,
    a_certificate_of_another_host,
    both_sides_hear_how_it_begins_and_ends,
    a_server_without_the_version,
}

async fn several_clients_on_one_server(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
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
            let client = certificate.client(client, runtime(), version);
            let remote = server.local_addr().unwrap();
            clients.spawn(async move {
                let session = connect(&*client, remote).await?;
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

/// From the beginning, and as long as there is a connection.
async fn each_side_knows_the_address_of_the_other(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
    let client = certificate.client(client, runtime(), Version::Draft22);
    let server_addr = server.local_addr().unwrap();
    let client_addr = client.local_addr().unwrap();
    let uri = format!("moqt://{server_addr}").parse().unwrap();
    let mut there = client.connect(server_addr, &uri).unwrap();
    assert_eq!(there.remote_addr(), Some(server_addr));
    let mut here = None;
    let (mut is_there, mut is_here) = (false, false);
    let test = poll_fn(|cx| {
        if here.is_none()
            && let Poll::Ready(connection) = server.poll_accept(cx)
        {
            let remote_addr = connection.as_ref().unwrap().remote_addr();
            assert_eq!(remote_addr, Some(client_addr));
            here = connection;
        }
        // The first one has to go on until the other is connected, too.
        for (side, is_connected) in [
            (Some(&mut there), &mut is_there),
            (here.as_mut(), &mut is_here),
        ] {
            let Some(side) = side else {
                continue;
            };
            if !*is_connected && let Poll::Ready(connected) = side.poll_connected(cx) {
                connected.unwrap();
                *is_connected = true;
            }
            while *is_connected && side.poll_read(cx).is_ready() {}
        }
        match is_there && is_here {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    });
    timeout(LIMIT, test).await.expect("too slow");
    assert_eq!(there.remote_addr(), Some(server_addr));
    assert_eq!(here.unwrap().remote_addr(), Some(client_addr));
}

/// A server whose track goes on while the tests run, for 100 objects.
async fn serve_stock(server: Arc<dyn Transport>, stock: Arc<Stock>) {
    let publish = async {
        for number in 0..100 {
            stock.push(number / 10, number % 10, vec![number as u8; 5000]);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stock.finish();
    };
    let accept = async {
        while let Some(connection) = poll_fn(|cx| server.poll_accept(cx)).await {
            let stock = stock.clone();
            tokio::spawn(async move {
                let session = MoQTSession::accept(runtime(), connection, Config::default()).await?;
                stock.serve(runtime(), session).await
            });
        }
    };
    tokio::join!(publish, accept);
}

/// Several clients at both versions, which come at different times. Each of them gets each
/// object once.
async fn late_subscribers_miss_nothing(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
    let stock = Arc::new(Stock::default());
    let serve = tokio::spawn(serve_stock(server.clone(), stock.clone()));
    let test = async {
        let mut clients = tokio::task::JoinSet::new();
        for number in 0..8 {
            let version = [Version::Draft18, Version::Draft22][number % 2];
            let client = certificate.client(client, runtime(), version);
            let remote = server.local_addr().unwrap();
            clients.spawn(async move {
                tokio::time::sleep(Duration::from_millis(50 * number as u64)).await;
                let session = connect(&*client, remote).await?;
                let request = from_the_past(full_track_name("a"), LocationFilter::None);
                let mut subscription = session.subscribe(request).await?;
                let received = collect(&mut subscription).await?;
                session.close().await;
                Ok::<_, Error>((version, received))
            });
        }
        while let Some(result) = clients.join_next().await {
            let (version, received) = result.unwrap().unwrap();
            let mut missing = stock.objects();
            missing.retain(|location, payload| received.objects.get(location) != Some(payload));
            let others = &received.others;
            assert!(
                missing.is_empty(),
                "{version:?} {:?} {others:?}",
                missing.keys()
            );
            assert_eq!(received.objects.len(), 100);
        }
        server.close();
        serve.await.unwrap();
    };
    timeout(LIMIT, test).await.expect("too slow");
}

/// FETCH and TRACK_STATUS, many at the same time in one session.
async fn objects_that_were_published_before(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
    let stock = Arc::new(Stock::default());
    let serve = tokio::spawn(serve_stock(server.clone(), stock.clone()));
    let test = async {
        for version in [Version::Draft18, Version::Draft22] {
            let client = certificate.client(client, runtime(), version);
            let remote = server.local_addr().unwrap();
            let session = connect(&*client, remote).await.unwrap();
            let mut fetches = tokio::task::JoinSet::new();
            // The track has to have ten groups.
            let largest = loop {
                let status = TrackStatus::new(full_track_name("a"));
                let status = session.track_status(status).await.unwrap();
                match status.largest {
                    Some(largest) if largest.group == 9 => break largest,
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            };
            assert!(largest.object <= 9);
            for group in 0..9 {
                let fetch = Fetch::new(full_track_name("a")).with_params(
                    FetchParameters::default().with_filter(LocationFilter::AbsoluteStartGroupEnd {
                        start: AbsoluteLocation::new(group, 0),
                        end_group: group,
                    }),
                );
                let mut fetch = session.fetch(fetch).unwrap();
                fetches.spawn(async move {
                    let mut collector = Collector::default();
                    while let Some(item) = fetch.next().await? {
                        collector.take(item);
                    }
                    fetch.fetch_ok().await?;
                    Ok::<_, Error>((group, collector.order))
                });
            }
            while let Some(result) = fetches.join_next().await {
                let (group, order) = result.unwrap().unwrap();
                let expected = (0..10).map(|object| AbsoluteLocation::new(group, object));
                assert!(order.into_iter().eq(expected));
            }
            session.close().await;
        }
        server.close();
        serve.await.unwrap();
    };
    timeout(LIMIT, test).await.expect("too slow");
}

/// Threads that do everything at the same time, and futures that are dropped at any
/// moment. In the end everything still works.
async fn futures_dropped_on_many_threads(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
    let track = Track {
        name: "short",
        priority: 128,
        interval: Duration::from_micros(200),
        size: 5_000,
        count: 20,
    };
    let serve = tokio::spawn(serve(server.clone(), vec![track]));
    let client = certificate.client(client, runtime(), Version::Draft22);
    let remote = server.local_addr().unwrap();
    let test = async {
        let mut clients = tokio::task::JoinSet::new();
        for number in 0..200_u64 {
            let client = client.clone();
            clients.spawn(async move {
                let whole = async {
                    let session = connect(&*client, remote).await?;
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
        let session = connect(&*client, remote).await.unwrap();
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
async fn important_data_overtakes_the_rest_on_a_slow_line(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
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
    let client = certificate.client(client, runtime(), Version::Draft22);
    let test = async {
        let session = connect(&*client, remote).await.unwrap();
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

/// What the client wants, a datagram, and the code of the side that closes.
async fn both_sides_hear_how_it_begins_and_ends(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
    let addr = server.local_addr().unwrap();
    let uri = format!("moqt://localhost:{}/a?b=c", addr.port());
    let code = SessionCloseErrorCode::new(0x12);
    for version in [Version::Draft18, Version::Draft22] {
        for client_closes in [true, false] {
            let client = certificate.client(client, runtime(), version);
            let connect = MoQTSession::<Endpoint>::connect(
                runtime(),
                &*client,
                addr,
                &uri,
                Config::default(),
            );
            let accept = async {
                let connection = poll_fn(|cx| server.poll_accept(cx)).await.unwrap();
                MoQTSession::accept(runtime(), connection, Config::default()).await
            };
            let test = async {
                let (client, server) = tokio::try_join!(connect, accept).unwrap();
                assert_eq!((client.version(), server.version()), (version, version));
                let setup = server.peer_setup();
                assert_eq!(setup.path.as_deref(), Some("/a?b=c"));
                let authority = uri["moqt://".len()..].split('/').next();
                assert_eq!(setup.authority.as_deref(), authority);

                let subscribe = client.subscribe(SubscribeRequest::new(full_track_name("one")));
                let publish = async {
                    let Some(Request::Subscribe(request)) = server.next_request().await? else {
                        panic!("no subscription");
                    };
                    let mut track = request.accept(SubscribeOk::default())?;
                    let payload = Bytes::from_static(b"in one packet");
                    track.datagram(ObjectHeader::new(0, 0), payload, false)?;
                    Ok(track)
                };
                let (mut subscription, _track) = tokio::try_join!(subscribe, publish).unwrap();
                loop {
                    let item = subscription.next().await.unwrap().expect("no datagram");
                    if let TrackItem::Datagram { payload, .. } = item {
                        assert_eq!(payload, "in one packet");
                        break;
                    }
                }

                let (closes, hears) = if client_closes {
                    (&client, &server)
                } else {
                    (&server, &client)
                };
                closes.close_with(code, "enough").await;
                let error = loop {
                    match hears.next_event().await {
                        Ok(event) => assert!(event.is_some()),
                        Err(error) => break error,
                    }
                };
                assert!(
                    matches!(error, Error::Closed { code: heard, by_peer: true } if heard == code),
                    "{error:?}"
                );
            };
            timeout(LIMIT, test).await.expect("too slow");
        }
    }
}

/// Neither side has a session then.
async fn a_server_without_the_version(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server_with(server, runtime(), &[Version::Draft18]);
    let client = certificate.client(client, runtime(), Version::Draft22);
    let addr = server.local_addr().unwrap();
    let accept = async {
        let connection = poll_fn(|cx| server.poll_accept(cx)).await.unwrap();
        MoQTSession::<Endpoint>::accept(runtime(), connection, Config::default()).await
    };
    let both = async { tokio::join!(connect(&*client, addr), accept) };
    let (client, server) = timeout(LIMIT, both).await.expect("too slow");
    println!("client: {client:?}\nserver: {server:?}");
    assert!(matches!(client, Err(Error::Transport(_))));
    assert!(matches!(server, Err(Error::Transport(_))));
}

/// The certificate is for the name in the URI, not for the address.
async fn the_name_of_a_host(client: Kind, server: Kind) {
    let certificate = Certificate::new();
    let server = certificate.server(server, runtime());
    tokio::spawn(serve(server.clone(), Vec::new()));
    let client = certificate.client(client, runtime(), Version::Draft22);
    let addr = server.local_addr().unwrap();
    let uri = format!("moqt://localhost:{}", addr.port());
    let session =
        MoQTSession::<Endpoint>::connect(runtime(), &*client, addr, &uri, Config::default());
    let session = timeout(LIMIT, session).await.expect("too slow").unwrap();
    session.close().await;
}

async fn a_certificate_of_another_host(client: Kind, server: Kind) {
    for (is_for, host) in [("localhost", "127.0.0.1"), ("127.0.0.1", "localhost")] {
        let certificate = Certificate::of(&[is_for]);
        let server = certificate.server(server, runtime());
        let acceptor = server.clone();
        tokio::spawn(async move {
            let mut sessions = Vec::new();
            while let Some(connection) = poll_fn(|cx| acceptor.poll_accept(cx)).await {
                // An error: the client has not trusted us.
                let session =
                    MoQTSession::<Endpoint>::accept(runtime(), connection, Config::default()).await;
                sessions.extend(session);
            }
        });
        let client = certificate.client(client, runtime(), Version::Draft22);
        let addr = server.local_addr().unwrap();
        for (host, is_right) in [(host, false), (is_for, true)] {
            let uri = format!("moqt://{host}:{}", addr.port());
            let session = MoQTSession::<Endpoint>::connect(
                runtime(),
                &*client,
                addr,
                &uri,
                Config::default(),
            );
            let session = timeout(LIMIT, session).await.expect("too slow");
            println!("{host} with one for {is_for}: {session:?}");
            assert_eq!(session.is_ok(), is_right);
            // It is us who refuses, not the server.
            assert!(is_right || matches!(session, Err(Error::Transport(_))));
        }
    }
}

/// What `tokio` alone does not do: ECN, our own address, and many datagrams with one
/// system call, if the system can do that.
#[tokio::test]
async fn the_socket_knows_ecn_and_batches() {
    let runtime = TokioRuntime;
    let socket = |address: &str| {
        let socket = std::net::UdpSocket::bind(address).unwrap();
        runtime.wrap_udp_socket(socket).unwrap()
    };
    let receiver = socket("0.0.0.0:0");
    let socket = socket(LOCALHOST);
    let mut poller = socket.clone().create_io_poller();
    let remote = (Ipv4Addr::LOCALHOST, receiver.local_addr().unwrap().port()).into();
    let segments = socket.max_transmit_segments().min(10);
    println!(
        "GSO: {}, GRO: {}, may fragment: {}",
        socket.max_transmit_segments(),
        receiver.max_receive_segments(),
        socket.may_fragment()
    );
    // Windows leaves the last one to routers.
    let codepoints = [EcnCodepoint::Ect0, EcnCodepoint::Ect1, EcnCodepoint::Ce];
    let mut buffer = vec![0; 2048 * receiver.max_receive_segments().max(1)];
    for round in 0..30 {
        let ecn = Some(codepoints[round % if cfg!(windows) { 2 } else { 3 }]);
        let size = 1000 + round;
        // The last one is shorter.
        let mut sent: Vec<_> = (0..segments)
            .map(|index| vec![(round + index) as u8; size])
            .collect();
        sent.last_mut().unwrap().truncate(100);
        let transmit = Transmit {
            destination: remote,
            ecn,
            contents: &sent.concat(),
            segment_size: (segments > 1).then_some(size),
            src_ip: None,
        };
        loop {
            poll_fn(|cx| poller.as_mut().poll_writable(cx))
                .await
                .unwrap();
            match socket.try_send(&transmit) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                result => break result.unwrap(),
            }
        }

        let mut received = Vec::new();
        while received.len() < segments {
            let mut metas = [RecvMeta::default()];
            let receive = poll_fn(|cx| {
                let mut buffers = [IoSliceMut::new(&mut buffer)];
                receiver.poll_recv(cx, &mut buffers, &mut metas)
            });
            let receive = timeout(Duration::from_secs(5), receive);
            assert_eq!(receive.await.expect("a packet is missing").unwrap(), 1);
            let [meta] = metas;
            assert_eq!(meta.addr, socket.local_addr().unwrap());
            assert_eq!(meta.dst_ip, Some(Ipv4Addr::LOCALHOST.into()));
            assert_eq!(meta.ecn, ecn);
            let datagrams = buffer[..meta.len].chunks(meta.stride);
            received.extend(datagrams.map(<[u8]>::to_vec));
        }
        assert_eq!(received, sent);
    }
}

/// With windows that are not ours, more can be in QUIC when the peer closes. An application that
/// was behind gets all of it.
#[cfg(feature = "web-transport-quinn")]
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_lost_at_the_end_with_a_large_window() {
    use moqt::transport::quic::quinn::transport_config;
    use moqt::transport::web_transport::quinn::{QuinnWebTransport, client_config};

    const WINDOW: u32 = 8 << 20;
    const SIZE: usize = 7 << 20;
    let test = async {
        for version in Version::ALL {
            let certificate = Certificate::new();
            let server = certificate.server(Kind::QuinnWeb, runtime());
            let mut quic = transport_config();
            quic.stream_receive_window(WINDOW.into());
            let quic = client_config(certificate.client_tls(), quic).unwrap();
            let local = LOCALHOST.parse().unwrap();
            let client = QuinnWebTransport::client(runtime(), local, quic, &[*version]).unwrap();
            let addr = server.local_addr().unwrap();
            let publish = async {
                let connection = poll_fn(|cx| server.poll_accept(cx)).await.unwrap();
                let session = MoQTSession::accept(runtime(), connection, Config::default());
                let session: MoQTSession = session.await.unwrap();
                let request = match session.next_request().await.unwrap() {
                    Some(Request::Subscribe(request)) => request,
                    other => panic!("{other:?}"),
                };
                let mut track = request.accept(SubscribeOk::default()).unwrap();
                let options = BeginSubgroupOptions::default();
                let stream = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options);
                let mut stream = stream.await.unwrap();
                let header = ObjectHeader::new(0, 0).with_subgroup(0);
                let payload = Bytes::from(vec![7; SIZE]);
                stream.object(header, payload).await.unwrap();
                stream.end_of_subgroup().unwrap();
                let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
                track.publish_done(done).unwrap();
                // Until it has arrived.
                tokio::time::sleep(Duration::from_secs(2)).await;
                session.close().await;
            };
            let read = async {
                let session = connect(&client, addr).await.unwrap();
                let request = SubscribeRequest::new(full_track_name("a"));
                let mut subscription = session.subscribe(request).await.unwrap();
                tokio::time::sleep(Duration::from_secs(4)).await;
                let mut received = 0;
                while let Some(item) = subscription.next().await.unwrap() {
                    if let TrackItem::ObjectPayload { payload, .. } = item {
                        received += payload.len();
                    }
                }
                assert_eq!(received, SIZE);
            };
            tokio::join!(publish, read);
        }
    };
    let limit = Duration::from_secs(30);
    timeout(limit, test).await.expect("this takes too long");
}
