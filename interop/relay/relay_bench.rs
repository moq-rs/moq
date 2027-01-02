//! How long the work of a relay keeps a thread, and how late live objects are because of it.
//!
//! `cargo bench -p interop --bench relay -- [filter] [--runs N]`, for example `video/10/`. A publisher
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
//! | `tiny/F` | like `fetch/F`, but all FETCH the same 40,000 objects of one byte, which the cache has |
//! | `stuck/F` | like `fetch/F`, but nobody reads what the FETCHes bring |
//! | `names/P` | `video/1/1`, and `P` sessions that publish namespaces and end them again, as fast as they can, with 32 sessions that hear of each |

#[allow(dead_code, unused_macros)]
#[path = "../../moqt/tests/common/sockets.rs"]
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
use moqt::proto::Version;
use moqt::proto::filter::LocationFilter;
use moqt::proto::message::{
    Fetch, FetchOk, PublishNamespace, SubscribeNamespace, SubscribeOk, SubscribeRequest,
    TrackStatusOk,
};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqt::proto::parameter::FetchParameters;
use moqt::proto::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqt::transport::quic::quinn::quinn;
use moqt::{
    Config, Error, FetchHandle, IncomingRequest, MoQTSession, Request, Runtime,
    SubscribeNamespaceHandle, TokioRuntime,
};
use moqx::relay::Relay;
use tokio::task::JoinSet;

use sockets::{Certificate, Kind};

const WARM_UP: Duration = Duration::from_secs(1);
const MEASURE: Duration = Duration::from_secs(3);
const RELAY_THREADS: usize = 4;
/// For the FETCHes: how many there are, and how long each of them is. The cache has no room for these.
const LARGE: (u64, usize) = (1_000, 20_000);
/// For these, it has.
const TINY: (u64, usize) = (40_000, 1);
/// How many sessions hear of the namespaces, and how many of those are published together.
const WATCHERS: usize = 32;
const NAMESPACES: usize = 32;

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
    old_objects: (u64, usize),
    /// Whether the session of the subscriber has the FETCHes, too.
    is_same_session: bool,
    is_stuck: bool,
    /// Sessions that only publish namespaces.
    busy: usize,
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
    ObjectHeader::new(group, object).with_subgroup(0)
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

/// All of it, or only what the cache of the relay does not have.
async fn serve_fetch(request: IncomingRequest<Fetch>, size: usize) -> Result<(), Error> {
    let Some(LocationFilter::AbsoluteRange { start, end }) = request.params.filter else {
        panic!("not the range of the subscriber: {request:?}");
    };
    let mut fetch = request.accept(FetchOk::new(end, true))?;
    let mut stream = fetch.begin_fetch().await?;
    let payload = Bytes::from(vec![7; size]);
    for object in start.object..=end.object {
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
                tokio::spawn(serve_fetch(request, workload.old_objects.1));
            }
            // The relay asks how far the track goes, if it does not know.
            Request::TrackStatus(request) => {
                let ok = TrackStatusOk::default()
                    .with_largest(AbsoluteLocation::new(0, workload.old_objects.0 - 1));
                request.accept(ok)?;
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
    // What is missing of an object, and its first bytes, which say when it was made.
    let mut open = HashMap::new();
    while let Some(item) = subscription.next().await? {
        match item {
            TrackItem::BeginObject {
                data_stream_id,
                length,
                ..
            } => {
                open.insert(data_stream_id, (length, Vec::new()));
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => {
                let (left, made) = open.get_mut(&data_stream_id).unwrap();
                let missing = 8 - made.len();
                made.extend_from_slice(&payload[..missing.min(payload.len())]);
                *left -= payload.len() as u64;
                if *left == 0 {
                    let made = u64::from_be_bytes(made[..].try_into().unwrap());
                    late.add(start.elapsed() - Duration::from_nanos(made));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// With this range, the relay does not have to ask how far the track goes.
fn fetch(session: &MoQTSession, name: String, objects: u64) -> Result<FetchHandle, Error> {
    let fetch = Fetch::new(track_name("old", name)).with_params(
        FetchParameters::default().with_filter(LocationFilter::AbsoluteRange {
            start: AbsoluteLocation::new(0, 0),
            end: AbsoluteLocation::new(0, objects - 1),
        }),
    );
    session.fetch(fetch)
}

/// One after another.
async fn keep_fetching(
    session: MoQTSession,
    number: usize,
    objects: u64,
    is_stuck: bool,
    fetched: Arc<AtomicU64>,
) -> Result<(), Error> {
    loop {
        let mut fetch = fetch(&session, number.to_string(), objects)?;
        if is_stuck {
            std::future::pending::<()>().await;
        }
        loop {
            let item = match fetch.next().await {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(error) => return Err(error),
            };
            if let TrackItem::ObjectPayload { payload, .. } = item {
                fetched.fetch_add(payload.len() as u64, Ordering::Relaxed);
            }
        }
    }
}

/// Publishes namespaces, and ends them when all are accepted, again and again.
async fn keep_naming(
    session: MoQTSession,
    number: usize,
    named: Arc<AtomicU64>,
) -> Result<(), Error> {
    loop {
        let requests = (0..NAMESPACES).map(|name| {
            let name = TrackNamespace::new(["busy".to_owned(), format!("{number}/{name}")]);
            let (session, request) = (session.clone(), PublishNamespace::new(name));
            tokio::spawn(async move { session.publish_namespace(request).await })
        });
        let requests: Vec<_> = requests.collect();
        let mut handles = Vec::new();
        for request in requests {
            // It is cancelled when the measurement is over.
            let Ok(handle) = request.await else {
                return Ok(());
            };
            handles.push(handle?);
        }
        named.fetch_add(handles.len() as u64, Ordering::Relaxed);
    }
}

async fn watch(mut namespaces: SubscribeNamespaceHandle) -> Result<(), Error> {
    while namespaces.next().await?.is_some() {}
    Ok(())
}

/// Without one of its tasks, a workload is another one, and the numbers mean nothing.
async fn go_on(tasks: &mut JoinSet<Result<(), Error>>, time: Duration) {
    tokio::select! {
        () = tokio::time::sleep(time) => {}
        Some(ended) = tasks.join_next() => {
            eprintln!("a task has ended too early: {ended:?}");
            std::process::exit(1);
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
        let mut tasks = JoinSet::new();
        let mut published = Vec::new();
        for name in ["live", "old"] {
            let publisher = net.connect().await;
            let namespace = PublishNamespace::new(TrackNamespace::new([name]));
            published.push(publisher.publish_namespace(namespace).await.unwrap());
            tasks.spawn(serve(publisher, workload, start));
        }

        let fetched = Arc::new(AtomicU64::new(0));
        let mut number = 0;
        for track in 0..workload.tracks {
            for _ in 0..workload.subscribers {
                let session = net.connect().await;
                if workload.is_same_session {
                    for number in 0..workload.fetches {
                        let (session, fetched) = (session.clone(), fetched.clone());
                        let (objects, _) = workload.old_objects;
                        let is_stuck = workload.is_stuck;
                        tasks.spawn(keep_fetching(session, number, objects, is_stuck, fetched));
                    }
                }
                tasks.spawn(subscribe(session, track, start, net.late.clone()));
            }
        }
        while !workload.is_same_session && number < workload.fetches {
            let session = net.connect().await;
            let fetched = fetched.clone();
            let track = if workload.old_objects == TINY {
                0
            } else {
                number
            };
            let (objects, _) = workload.old_objects;
            let is_stuck = workload.is_stuck;
            tasks.spawn(keep_fetching(session, track, objects, is_stuck, fetched));
            number += 1;
        }
        let named = Arc::new(AtomicU64::new(0));
        for _ in 0..if workload.busy > 0 { WATCHERS } else { 0 } {
            let request = SubscribeNamespace::new(TrackNamespace::new(["busy"]));
            let session = net.connect().await;
            tasks.spawn(watch(session.subscribe_namespace(request).await.unwrap()));
        }
        for number in 0..workload.busy {
            tasks.spawn(keep_naming(net.connect().await, number, named.clone()));
        }
        go_on(&mut tasks, WARM_UP).await;
        for times in [&net.late, &net.driver, &net.relay] {
            times.clear();
        }
        fetched.store(0, Ordering::Relaxed);
        named.store(0, Ordering::Relaxed);
        go_on(&mut tasks, MEASURE).await;
        let objects = net.late.0.lock().unwrap().len();
        let seconds = MEASURE.as_secs_f64();
        let fetched = fetched.load(Ordering::Relaxed) as f64 * 8.0 / seconds / 1e9;
        let named = named.load(Ordering::Relaxed) as f64 / seconds;
        println!(
            "{name:14} {objects:7} {} | {} | {} | {named:7.0} | {fetched:6.3}",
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
        old_objects: LARGE,
        is_same_session: false,
        is_stuck: false,
        busy: 0,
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
        ("tiny", false, false),
        ("stuck", false, true),
    ] {
        for fetches in [1, 4, 16] {
            let workload = Workload {
                fetches,
                old_objects: if kind == "tiny" { TINY } else { LARGE },
                is_same_session,
                is_stuck,
                ..media(1, 1, 30, 25_000)
            };
            workloads.push((format!("{kind}/{fetches}"), workload));
        }
    }
    for busy in [1, 4, 16] {
        let workload = Workload {
            busy,
            ..media(1, 1, 30, 25_000)
        };
        workloads.push((format!("names/{busy}"), workload));
    }
    println!("microseconds: median, 99th percentile, longest");
    println!(
        "{:14} {:>7} {:>24} | {:>24} | {:>24} | names/s | Gbit/s of FETCH",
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
