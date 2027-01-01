//! How long the work of a relay keeps a thread, and how late live objects are because of it.
//!
//! `cargo bench -p moqt --bench relay -- [filter] [--runs N]`, for example `video/10/`. A publisher
//! and all subscribers have a session each with one relay, over loopback. The relay has threads of
//! its own. Nothing in the library is counted: the tasks are timed from outside.
//!
//! | Column | |
//! | --- | --- |
//! | late | from the moment when the publisher has an object until a subscriber has all of it |
//! | driver | one poll of the driver of a session in the relay |
//! | relay | one poll of `Relay::run`, with the lock of the relay for most of the time |
//!
//! | Workload | |
//! | --- | --- |
//! | `video/T/S` | `T` tracks with `S` subscribers each, 30 objects a second of 25,000 bytes |
//! | `audio/T/S` | the same with 50 objects a second of 200 bytes |
//! | `fetch/F` | `video/1/1`, and `F` sessions that FETCH 20 MB each from another publisher, again and again |
//! | `same/F` | the same, but the session of the subscriber also has the FETCHes |
//! | `stuck/F` | like `fetch/F`, but nobody reads what the FETCHes bring |

#[allow(dead_code)]
#[path = "../../moqx/src/relay.rs"]
mod relay;
#[allow(dead_code, unused_macros)]
#[path = "../tests/common/sockets.rs"]
mod sockets;

use std::collections::HashMap;
use std::future::poll_fn;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqr::RelaySettings;
use moqt::proto::{
    AbsoluteLocation, BeginSubgroupOptions, Fetch, FetchOk, FullTrackName, LocationFilter,
    ObjectHeader, PublishNamespace, SubgroupIdFormat, SubscribeOk, SubscribeRequest, TrackItem,
    TrackNamespace, Version,
};
use moqt::transport::quic::quinn::quinn;
use moqt::{
    Config, Error, FetchHandle, IncomingRequest, MoQTSession, Request, Runtime, TokioRuntime,
};

use relay::Relay;
use sockets::{Certificate, Kind};

const WARM_UP: Duration = Duration::from_secs(1);
const MEASURE: Duration = Duration::from_secs(3);
const RELAY_THREADS: usize = 4;
/// Of the track for the FETCHes.
const OLD_OBJECTS: u64 = 1000;
const OLD_OBJECT_BYTES: usize = 20_000;

// --- Times

/// From many tasks.
#[derive(Debug, Default)]
struct Times(Mutex<Vec<u32>>);

impl Times {
    fn add(&self, time: Duration) {
        let nanos = u32::try_from(time.as_nanos()).unwrap_or(u32::MAX);
        self.0.lock().unwrap().push(nanos);
    }

    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    /// The median, the 99th percentile and the longest, in microseconds.
    fn report(&self) -> String {
        let mut times = std::mem::take(&mut *self.0.lock().unwrap());
        times.sort_unstable();
        let Some(longest) = times.last() else {
            return format!("{:>24}", "-");
        };
        let at = |percent: usize| f64::from(times[(times.len() - 1) * percent / 100]) / 1e3;
        let longest = f64::from(*longest) / 1e3;
        format!("{:7.0} {:7.0} {longest:8.0}", at(50), at(99))
    }
}

/// A task whose polls are timed.
struct TimedTask<F: ?Sized> {
    task: Pin<Box<F>>,
    times: Arc<Times>,
}

impl<F: Future + ?Sized> Future for TimedTask<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let start = Instant::now();
        let result = self.task.as_mut().poll(cx);
        self.times.add(start.elapsed());
        result
    }
}

/// Tokio, with a look at the tasks that it gets.
#[derive(Debug)]
struct Watched(Arc<Times>);

impl Runtime for Watched {
    fn new_timer(&self, at: Instant) -> Pin<Box<dyn quinn::AsyncTimer>> {
        TokioRuntime.new_timer(at)
    }

    fn spawn(&self, task: Pin<Box<dyn Future<Output = ()> + Send>>) {
        let times = self.0.clone();
        tokio::spawn(TimedTask { task, times });
    }

    fn wrap_udp_socket(&self, socket: UdpSocket) -> io::Result<Arc<dyn quinn::AsyncUdpSocket>> {
        TokioRuntime.wrap_udp_socket(socket)
    }
}

// --- The network

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(TokioRuntime)
}

/// What is live has a publisher of its own, so that the FETCHes only meet it in the relay.
fn track_name(publisher: &'static str, name: String) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new([publisher]), name)
}

#[derive(Debug, Clone, Copy)]
struct Workload {
    tracks: usize,
    subscribers: usize,
    interval: Duration,
    size: usize,
    fetches: usize,
    /// Whether the session of the subscriber has the FETCHes, too.
    is_same_session: bool,
    is_stuck: bool,
}

struct Net {
    certificate: Certificate,
    addr: SocketAddr,
    late: Arc<Times>,
    driver: Arc<Times>,
    relay: Arc<Times>,
}

impl Net {
    /// On the runtime of the relay.
    async fn serve() -> Self {
        let certificate = Certificate::new();
        let server = certificate.server(Kind::Quinn, runtime());
        let [late, driver, relay] = [(); 3].map(|()| Arc::new(Times::default()));
        let addr = server.local_addr().unwrap();
        let (drivers, polls) = (driver.clone(), relay.clone());
        tokio::spawn(async move {
            let relay = Relay::new(runtime(), RelaySettings::default());
            while let Some(connection) = poll_fn(|cx| server.poll_accept(cx)).await {
                let (relay, drivers, times) = (relay.clone(), drivers.clone(), polls.clone());
                let watched = Arc::new(Watched(drivers));
                tokio::spawn(async move {
                    let session = MoQTSession::accept(watched, connection, Config::default());
                    let task = Box::pin(relay.run(session.await?));
                    TimedTask { task, times }.await
                });
            }
        });
        Self {
            certificate,
            addr,
            late,
            driver,
            relay,
        }
    }

    async fn connect(&self) -> MoQTSession {
        let client = self
            .certificate
            .client(Kind::Quinn, runtime(), Version::Draft22);
        let uri = format!("moqt://{}", self.addr);
        let session = MoQTSession::connect(runtime(), &*client, self.addr, &uri, Config::default());
        session.await.unwrap()
    }
}

// --- The publisher

/// The first bytes of each object say when it was made.
fn payload(start: Instant, size: usize) -> Bytes {
    let mut payload = vec![7; size];
    let now = start.elapsed().as_nanos() as u64;
    payload[..8].copy_from_slice(&now.to_be_bytes());
    payload.into()
}

fn header(group: u64, object: u64) -> ObjectHeader {
    let mut header = ObjectHeader::new(group, object);
    header.subgroup = Some(0);
    header
}

/// A group for each second. The tracks are not all due at the same time.
async fn publish(
    request: IncomingRequest<SubscribeRequest>,
    workload: Workload,
    start: Instant,
) -> Result<(), Error> {
    let name = String::from_utf8_lossy(&request.full_track_name.track_name).into_owned();
    let track: u32 = name.parse().unwrap();
    let mut publisher = request.accept(SubscribeOk::default())?;
    let objects = (Duration::from_secs(1).as_nanos() / workload.interval.as_nanos()) as u64;
    let phase = workload.interval * track / workload.tracks as u32;
    let mut due = tokio::time::Instant::now() + phase;
    for group in 0.. {
        let (zero, options) = (SubgroupIdFormat::Zero, BeginSubgroupOptions::default());
        let stream = publisher.begin_subgroup(group, zero, None, options);
        let mut stream = stream.await?;
        for object in 0..objects {
            tokio::time::sleep_until(due).await;
            due += workload.interval;
            let payload = payload(start, workload.size);
            stream.object(header(group, object), payload).await?;
        }
        stream.end_of_subgroup()?;
    }
    Ok(())
}

async fn serve_fetch(request: IncomingRequest<Fetch>) -> Result<(), Error> {
    let end = AbsoluteLocation::new(0, OLD_OBJECTS - 1);
    let mut fetch = request.accept(FetchOk::new(end, true))?;
    let mut stream = fetch.begin_fetch().await?;
    let payload = Bytes::from(vec![7; OLD_OBJECT_BYTES]);
    for object in 0..OLD_OBJECTS {
        stream.object(header(0, object), payload.clone()).await?;
    }
    stream.end_of_fetch()
}

async fn serve(session: MoQTSession, workload: Workload, start: Instant) -> Result<(), Error> {
    while let Some(request) = session.next_request().await? {
        match request {
            Request::Subscribe(request) => {
                tokio::spawn(publish(request, workload, start));
            }
            Request::Fetch(request) => {
                tokio::spawn(serve_fetch(request));
            }
            other => panic!("{other:?}"),
        }
    }
    Ok(())
}

// --- The subscribers

async fn subscribe(
    session: MoQTSession,
    track: usize,
    start: Instant,
    late: Arc<Times>,
) -> Result<(), Error> {
    let request = SubscribeRequest::new(track_name("live", track.to_string()));
    let mut subscription = session.subscribe(request).await?;
    // What is missing of an object, and when it was made.
    let mut open = HashMap::new();
    while let Some(item) = subscription.next().await? {
        match item {
            TrackItem::BeginObject {
                data_stream_id,
                length,
                ..
            } => {
                open.insert(data_stream_id, (length, None));
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => {
                let (left, made) = open.get_mut(&data_stream_id).unwrap();
                let made = *made.get_or_insert_with(|| {
                    let first = payload[..8].try_into().expect("a piece has the whole time");
                    Duration::from_nanos(u64::from_be_bytes(first))
                });
                *left -= payload.len() as u64;
                if *left == 0 {
                    late.add(start.elapsed() - made);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn fetch(session: &MoQTSession, name: String) -> Result<FetchHandle, Error> {
    let mut fetch = Fetch::new(track_name("old", name));
    fetch.params.filter = Some(LocationFilter::None);
    session.fetch(fetch)
}

/// One after another. Each FETCHer has a track of its own, which is too long for the cache.
async fn keep_fetching(
    session: MoQTSession,
    number: usize,
    is_stuck: bool,
    fetched: Arc<AtomicU64>,
) -> Result<(), Error> {
    loop {
        let mut fetch = fetch(&session, number.to_string())?;
        if is_stuck {
            std::future::pending::<()>().await;
        }
        while let Some(item) = fetch.next().await? {
            if let TrackItem::ObjectPayload { payload, .. } = item {
                fetched.fetch_add(payload.len() as u64, Ordering::Relaxed);
            }
        }
    }
}

fn measure(name: &str, workload: Workload) {
    let threads = |count| {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(count).enable_all().build().unwrap()
    };
    let (relay, clients) = (threads(RELAY_THREADS), threads(8));
    let net = relay.block_on(async { tokio::spawn(Net::serve()).await.unwrap() });
    clients.block_on(async {
        let start = Instant::now();
        let mut published = Vec::new();
        for name in ["live", "old"] {
            let publisher = net.connect().await;
            let namespace = PublishNamespace::new(TrackNamespace::new([name]));
            published.push(publisher.publish_namespace(namespace).await.unwrap());
            tokio::spawn(serve(publisher, workload, start));
        }

        let fetched = Arc::new(AtomicU64::new(0));
        let mut number = 0;
        for track in 0..workload.tracks {
            for _ in 0..workload.subscribers {
                let session = net.connect().await;
                if workload.is_same_session {
                    for number in 0..workload.fetches {
                        let (session, fetched) = (session.clone(), fetched.clone());
                        let is_stuck = workload.is_stuck;
                        tokio::spawn(keep_fetching(session, number, is_stuck, fetched));
                    }
                }
                tokio::spawn(subscribe(session, track, start, net.late.clone()));
            }
        }
        while !workload.is_same_session && number < workload.fetches {
            let session = net.connect().await;
            let fetched = fetched.clone();
            tokio::spawn(keep_fetching(session, number, workload.is_stuck, fetched));
            number += 1;
        }
        tokio::time::sleep(WARM_UP).await;
        for times in [&net.late, &net.driver, &net.relay] {
            times.clear();
        }
        fetched.store(0, Ordering::Relaxed);
        tokio::time::sleep(MEASURE).await;
        let objects = net.late.0.lock().unwrap().len();
        let seconds = MEASURE.as_secs_f64();
        let fetched = fetched.load(Ordering::Relaxed) as f64 * 8.0 / seconds / 1e9;
        println!(
            "{name:14} {objects:7} {} | {} | {} | {fetched:6.3}",
            net.late.report(),
            net.driver.report(),
            net.relay.report(),
        );
    });
    clients.shutdown_timeout(Duration::from_millis(100));
    relay.shutdown_timeout(Duration::from_millis(100));
}

fn main() {
    let (mut filter, mut runs) = (String::new(), 1);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runs" => runs = args.next().and_then(|n| n.parse().ok()).expect("a number"),
            // From Cargo.
            "--bench" => {}
            _ => filter = arg,
        }
    }
    let media = |tracks, subscribers, per_second, size| Workload {
        tracks,
        subscribers,
        interval: Duration::from_secs(1) / per_second,
        size,
        fetches: 0,
        is_same_session: false,
        is_stuck: false,
    };
    let mut workloads = Vec::new();
    for (tracks, subscribers) in [(1, 1), (1, 10), (1, 50), (10, 1), (50, 1)] {
        let workload = media(tracks, subscribers, 30, 25_000);
        workloads.push((format!("video/{tracks}/{subscribers}"), workload));
    }
    for (tracks, subscribers) in [(1, 1), (1, 100), (1, 300), (1, 1000), (100, 1), (300, 1)] {
        let workload = media(tracks, subscribers, 50, 200);
        workloads.push((format!("audio/{tracks}/{subscribers}"), workload));
    }
    for (kind, is_same_session, is_stuck) in [
        ("fetch", false, false),
        ("same", true, false),
        ("stuck", false, true),
    ] {
        for fetches in [1, 4, 16] {
            let workload = Workload {
                fetches,
                is_same_session,
                is_stuck,
                ..media(1, 1, 30, 25_000)
            };
            workloads.push((format!("{kind}/{fetches}"), workload));
        }
    }
    println!("microseconds: median, 99th percentile, longest");
    println!(
        "{:14} {:>7} {:>24} | {:>24} | {:>24} | Gbit/s of FETCH",
        "workload", "objects", "late", "driver", "relay"
    );
    for _ in 0..runs {
        for (name, workload) in &workloads {
            if name.contains(&filter) {
                measure(name, *workload);
            }
        }
    }
}
