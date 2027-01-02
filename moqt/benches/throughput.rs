//! How much data a server can send to its clients over loopback, with each transport and draft,
//! next to what `quinn` can do without MOQT. And how late the objects arrive at a fixed rate.
//!
//! `cargo bench -p moqt --all-features --bench throughput -- [filter] [--runs N]`, for example
//! `draft22/quinn/4`. All workloads once are one run, so the runs of a workload are spread over
//! the whole time. The numbers of two computers cannot be compared, and those of a busy one say
//! nothing.
//!
//! With `--half-of FILE`, each workload gets half of its median throughput in that file, which is
//! the output of this program, and reports the latency. Keep the file: a later version is only
//! comparable at the same rate. Cargo starts benchmarks in the folder of the package, so better
//! give the whole path.
//!
//! The latency of an object is the time from the moment when it is due until the client has all
//! of it. So it also has the time that a late publisher needs, and no delay hides.

#[allow(dead_code, unused_macros)]
#[path = "../tests/common/sockets.rs"]
mod sockets;

use std::collections::HashMap;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqt::proto::Version;
use moqt::proto::message::{SubscribeOk, SubscribeRequest};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::transport::quic::quinn::{client_config, quinn, server_config, transport_config};
use moqt::{Config, Error, MoQTSession, Request, Runtime, TokioRuntime, TrackPublisher};
use tokio::sync::{mpsc, oneshot};

use sockets::{Certificate, Kind, LOCALHOST};

const WARM_UP: Duration = Duration::from_millis(500);
const MEASURE: Duration = Duration::from_millis(1500);
/// After the last object is due. What has not arrived then counts as dropped.
const GRACE: Duration = Duration::from_secs(1);

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(TokioRuntime)
}

struct Args {
    filter: String,
    runs: usize,
    /// For each workload the bits per second of all clients together.
    rates: Option<HashMap<String, f64>>,
}

impl Args {
    fn parse() -> Self {
        let (mut filter, mut runs, mut rates) = (String::new(), 1, None);
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--runs" => runs = args.next().and_then(|n| n.parse().ok()).expect("a number"),
                "--half-of" => {
                    let file = args.next().expect("a file");
                    rates = Some(half_of(&std::fs::read_to_string(file).expect("a file")));
                }
                // From Cargo.
                "--bench" => {}
                _ => filter = arg,
            }
        }
        Self {
            filter,
            runs,
            rates,
        }
    }
}

/// Half of the median of each workload.
fn half_of(throughput: &str) -> HashMap<String, f64> {
    let mut runs: HashMap<String, Vec<f64>> = HashMap::new();
    for line in throughput.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        if let [name, _, speed, "Gbit/s"] = words[..] {
            let speed = speed.parse::<f64>().expect("a number");
            runs.entry(name.to_owned()).or_default().push(speed * 1e9);
        }
    }
    let half = |mut speeds: Vec<f64>| {
        speeds.sort_by(f64::total_cmp);
        speeds[speeds.len() / 2] / 2.0
    };
    let runs = runs.into_iter();
    runs.map(|(name, speeds)| (name, half(speeds))).collect()
}

#[derive(Debug, Clone, Copy)]
struct Workload {
    kind: Kind,
    version: Version,
    clients: usize,
    size: usize,
}

fn main() {
    let args = Args::parse();
    let kinds = [
        ("quinn", Kind::Quinn),
        #[cfg(feature = "transport-quiche")]
        ("quiche", Kind::Quiche),
        #[cfg(feature = "web-transport-quinn")]
        ("web-quinn", Kind::QuinnWeb),
        #[cfg(feature = "web-transport-quiche")]
        ("web-quiche", Kind::QuicheWeb),
    ];
    println!("draft/transport/clients/bytes per object, protocol, all clients together");
    for _ in 0..args.runs {
        for size in [1 << 20, 10_000] {
            for clients in [1, 4, 16] {
                let name = format!("without-moqt/{clients}/{size}");
                if name.contains(&args.filter) && args.rates.is_none() {
                    measure(&name, "quic", async |received| {
                        without_moqt(clients, size, received).await;
                    });
                }
                for (draft, version) in
                    [("draft18", Version::Draft18), ("draft22", Version::Draft22)]
                {
                    for (transport, kind) in kinds {
                        let name = format!("{draft}/{transport}/{clients}/{size}");
                        if !name.contains(&args.filter) {
                            continue;
                        }
                        let workload = Workload {
                            kind,
                            version,
                            clients,
                            size,
                        };
                        // With WebTransport, ALPN is always `h3`.
                        let protocol = match transport.starts_with("web-") {
                            true => format!("h3+{}", version.alpn()),
                            false => version.alpn().to_owned(),
                        };
                        if let Some(rates) = &args.rates {
                            let rate = *rates.get(&name).expect("this workload is in the file");
                            measure_latency(&name, &protocol, workload, rate);
                        } else {
                            measure(&name, &protocol, async |received| {
                                with_moqt(workload, received).await;
                            });
                        }
                    }
                }
            }
        }
    }
}

/// `begin` starts tasks that count what the clients receive.
fn measure(name: &str, protocol: &str, begin: impl AsyncFnOnce(Arc<AtomicU64>)) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let received = Arc::new(AtomicU64::new(0));
        begin(received.clone()).await;
        tokio::time::sleep(WARM_UP).await;
        let (start, before) = (Instant::now(), received.load(Ordering::Relaxed));
        tokio::time::sleep(MEASURE).await;
        let bytes = received.load(Ordering::Relaxed) - before;
        let speed = bytes as f64 * 8.0 / start.elapsed().as_secs_f64() / 1e9;
        println!("{name:28} {protocol:11} {speed:7.3} Gbit/s");
    });
    runtime.shutdown_timeout(Duration::from_millis(100));
}

fn full_track_name() -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["bench"]), "bulk")
}

// --- With MOQT

/// One session for each client, with its publisher. Both sides speak only this draft.
async fn connect(workload: Workload) -> Vec<(MoQTSession, MoQTSession)> {
    let Workload {
        kind,
        version,
        clients,
        ..
    } = workload;
    let certificate = Certificate::new();
    let server = certificate.server_with(kind, runtime(), &[version]);
    let remote = server.local_addr().unwrap();
    let mut sessions = Vec::new();
    for _ in 0..clients {
        let accept = async {
            let connection = poll_fn(|cx| server.poll_accept(cx)).await.unwrap();
            MoQTSession::accept(runtime(), connection, Config::default()).await
        };
        let client = certificate.client(kind, runtime(), version);
        let uri = format!("moqt://{remote}");
        let connect = MoQTSession::connect(runtime(), &*client, remote, &uri, Config::default());
        let (publisher, subscriber) = tokio::join!(accept, connect);
        let (publisher, subscriber) = (publisher.unwrap(), subscriber.unwrap());
        assert_eq!(publisher.version(), version);
        assert_eq!(subscriber.version(), version);
        sessions.push((publisher, subscriber));
    }
    // The server belongs to its sessions now, but it has to take their packets.
    tokio::spawn(async move { while poll_fn(|cx| server.poll_accept(cx)).await.is_some() {} });
    sessions
}

async fn with_moqt(workload: Workload, received: Arc<AtomicU64>) {
    for (publisher, subscriber) in connect(workload).await {
        tokio::spawn(async move {
            let mut track = accept_subscriber(&publisher).await?;
            let payload = Bytes::from(vec![7; workload.size]);
            for group in 0.. {
                publish_object(&mut track, group, &payload).await?;
            }
            Ok::<_, Error>(())
        });
        let received = received.clone();
        tokio::spawn(async move {
            let request = SubscribeRequest::new(full_track_name());
            let mut subscription = subscriber.subscribe(request).await?;
            while let Some(item) = subscription.next().await? {
                if let TrackItem::ObjectPayload { payload, .. } = item {
                    received.fetch_add(payload.len() as u64, Ordering::Relaxed);
                }
            }
            Ok::<_, Error>(())
        });
    }
}

async fn accept_subscriber(session: &MoQTSession) -> Result<TrackPublisher, Error> {
    match session.next_request().await? {
        Some(Request::Subscribe(request)) => request.accept(SubscribeOk::default()),
        other => panic!("{other:?}"),
    }
}

/// Each object has a group and a stream of its own.
async fn publish_object(
    track: &mut TrackPublisher,
    group: u64,
    payload: &Bytes,
) -> Result<(), Error> {
    let options = BeginSubgroupOptions::default();
    let stream = track.begin_subgroup(group, SubgroupIdFormat::Zero, None, options);
    let mut stream = stream.await?;
    let header = ObjectHeader::new(group, 0).with_subgroup(0);
    stream.object(header, payload.clone()).await?;
    stream.end_of_subgroup()
}

// --- At a fixed rate

/// Object `n` of all clients is due at `start + n * interval`. Its group is `n`, so the client
/// knows when it was due, and the objects are the same as without a rate.
#[derive(Debug, Clone, Copy)]
struct Schedule {
    start: Instant,
    interval: Duration,
}

impl Schedule {
    fn due(&self, group: u64) -> Instant {
        self.start + Duration::from_secs_f64(self.interval.as_secs_f64() * group as f64)
    }

    /// The first one that is due at this time or later.
    fn first_after(&self, time: Duration) -> u64 {
        (time.as_secs_f64() / self.interval.as_secs_f64()).ceil() as u64
    }
}

/// On a thread of its own, because the timers of `tokio` have only milliseconds.
fn keep_pace(
    schedule: Schedule,
    groups: std::ops::Range<u64>,
    publishers: &[mpsc::UnboundedSender<u64>],
) {
    for group in groups {
        let due = schedule.due(group);
        loop {
            let left = due.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            } else if left > Duration::from_millis(5) {
                std::thread::sleep(left - Duration::from_millis(3));
            } else {
                std::hint::spin_loop();
            }
        }
        let publisher = &publishers[group as usize % publishers.len()];
        if publisher.send(group).is_err() {
            return;
        }
    }
}

fn measure_latency(name: &str, protocol: &str, workload: Workload, rate: f64) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let interval = Duration::from_secs_f64(workload.size as f64 * 8.0 / rate);
    // When each object arrived.
    let arrived = Arc::new(Mutex::new(Vec::new()));
    let (schedule, measured) = runtime.block_on(async {
        let mut publishers = Vec::new();
        for (publisher, subscriber) in connect(workload).await {
            let (due, mut next) = mpsc::unbounded_channel();
            let (ready, is_ready) = oneshot::channel();
            tokio::spawn(async move {
                let mut track = accept_subscriber(&publisher).await?;
                let payload = Bytes::from(vec![7; workload.size]);
                while let Some(group) = next.recv().await {
                    publish_object(&mut track, group, &payload).await?;
                }
                // Until the last object is there.
                publisher.next_request().await.map(drop)
            });
            let arrived = arrived.clone();
            tokio::spawn(async move {
                let request = SubscribeRequest::new(full_track_name());
                let mut subscription = subscriber.subscribe(request).await?;
                let _ = ready.send(());
                let mut open = HashMap::new();
                while let Some(item) = subscription.next().await? {
                    match item {
                        TrackItem::BeginObject {
                            data_stream_id,
                            header,
                            length,
                            ..
                        } => {
                            open.insert(data_stream_id, (header.group, length));
                        }
                        TrackItem::ObjectPayload {
                            data_stream_id,
                            payload,
                        } => {
                            let (group, left) = open.get_mut(&data_stream_id).unwrap();
                            *left -= payload.len() as u64;
                            if *left == 0 {
                                arrived.lock().unwrap().push((*group, Instant::now()));
                                open.remove(&data_stream_id);
                            }
                        }
                        _ => {}
                    }
                }
                Ok::<_, Error>(())
            });
            is_ready.await.unwrap();
            publishers.push(due);
        }
        let start = Instant::now();
        let schedule = Schedule { start, interval };
        let end = schedule.first_after(WARM_UP + MEASURE);
        let pace = std::thread::spawn(move || keep_pace(schedule, 0..end, &publishers));
        tokio::time::sleep(WARM_UP + MEASURE).await;
        let give_up = Instant::now() + GRACE;
        while (arrived.lock().unwrap().len() as u64) < end && Instant::now() < give_up {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pace.join().unwrap();
        (schedule, schedule.first_after(WARM_UP)..end)
    });
    runtime.shutdown_timeout(Duration::from_millis(100));

    let arrived = std::mem::take(&mut *arrived.lock().unwrap());
    let offered = measured.end - measured.start;
    let arrived = arrived.iter().filter(|(group, _)| measured.contains(group));
    let (mut latencies, last) =
        arrived.fold((vec![], schedule.start), |(mut all, last), arrived| {
            let &(group, at) = arrived;
            all.push(at - schedule.due(group));
            (all, last.max(at))
        });
    latencies.sort_unstable();
    let delivered = latencies.len();
    let percentile = |percent: usize| {
        let index = (delivered * percent / 100).min(delivered.saturating_sub(1));
        let latency = latencies.get(index).copied().unwrap_or(Duration::MAX);
        latency.as_secs_f64() * 1e3
    };
    // From the first one that was due until the last one was there, but not less than planned.
    let time = (last - schedule.start).max(WARM_UP + MEASURE) - WARM_UP;
    let achieved = (delivered * workload.size * 8) as f64 / time.as_secs_f64() / 1e9;
    let (rate, dropped) = (rate / 1e9, offered - delivered as u64);
    println!(
        "{name:28} {protocol:11} offered {rate:7.4} achieved {achieved:7.4} Gbit/s, \
         {delivered:6} delivered {dropped:4} dropped, p50 {:7.3} p99 {:7.3} ms",
        percentile(50),
        percentile(99),
    );
}

// --- Without

async fn without_moqt(clients: usize, size: usize, received: Arc<AtomicU64>) {
    let certificate = Certificate::new();
    let versions = &[Version::Draft22];
    let config = server_config(certificate.server_tls(), versions, transport_config()).unwrap();
    let local: SocketAddr = LOCALHOST.parse().unwrap();
    let server = quinn::Endpoint::server(config, local).unwrap();
    let remote = server.local_addr().unwrap();
    tokio::spawn(async move {
        while let Some(incoming) = server.accept().await {
            tokio::spawn(async move {
                let connection = incoming.await?;
                let payload = Bytes::from(vec![7; size]);
                loop {
                    let mut stream = connection.open_uni().await?;
                    stream.write_all(&payload).await?;
                    stream.finish()?;
                }
                #[allow(unreachable_code)]
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            });
        }
    });
    for _ in 0..clients {
        let client = quinn::Endpoint::client(local).unwrap();
        let config = client_config(certificate.client_tls(), versions, transport_config());
        let connection = client.connect_with(config.unwrap(), remote, "localhost");
        let connection = connection.unwrap().await.unwrap();
        let received = received.clone();
        tokio::spawn(async move {
            let _client = client;
            while let Ok(mut stream) = connection.accept_uni().await {
                let received = received.clone();
                tokio::spawn(async move {
                    while let Ok(Some(chunk)) = stream.read_chunk(usize::MAX, false).await {
                        received.fetch_add(chunk.bytes.len() as u64, Ordering::Relaxed);
                    }
                });
            }
        });
    }
}
