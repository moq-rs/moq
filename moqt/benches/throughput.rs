//! How much data a server can send to its clients over loopback, with each transport, next to
//! what `quinn` can do without MOQT.
//!
//! `cargo bench -p moqt --all-features -- [filter]`, for example `quinn/4`. The numbers of two
//! computers cannot be compared, and those of a busy one say nothing.

#[allow(dead_code, unused_macros)]
#[path = "../tests/common/sockets.rs"]
mod sockets;

use std::future::poll_fn;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqt::proto::{
    BeginSubgroupOptions, FullTrackName, ObjectHeader, SubgroupIdFormat, SubscribeOk,
    SubscribeRequest, TrackItem, TrackNamespace, Version,
};
use moqt::transport::quic::quinn::{client_config, quinn, server_config, transport_config};
use moqt::{Config, Error, MoQSession, Request, Runtime, TokioRuntime};

use sockets::{Certificate, Kind, LOCALHOST};

const WARM_UP: Duration = Duration::from_millis(500);
const MEASURE: Duration = Duration::from_millis(1500);

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(TokioRuntime)
}

fn main() {
    // Cargo adds `--bench`.
    let filter = std::env::args().skip(1).find(|arg| !arg.starts_with("--"));
    let filter = filter.unwrap_or_default();
    let kinds = [
        ("quinn", Kind::Quinn),
        #[cfg(feature = "transport-quiche")]
        ("quiche", Kind::Quiche),
        #[cfg(feature = "web-transport-quinn")]
        ("web-quinn", Kind::QuinnWeb),
        #[cfg(feature = "web-transport-quiche")]
        ("web-quiche", Kind::QuicheWeb),
    ];
    println!("transport/clients/bytes per stream: Gbit/s of all clients together");
    for size in [1 << 20, 10_000] {
        for clients in [1, 4, 16] {
            let name = format!("without-moqt/{clients}/{size}");
            if name.contains(&filter) {
                measure(&name, async |received| {
                    without_moqt(clients, size, received).await;
                });
            }
            for (transport, kind) in kinds {
                let name = format!("{transport}/{clients}/{size}");
                if name.contains(&filter) {
                    measure(&name, async |received| {
                        with_moqt(kind, clients, size, received).await;
                    });
                }
            }
        }
    }
}

/// `begin` starts tasks that count what the clients receive.
fn measure(name: &str, begin: impl AsyncFnOnce(Arc<AtomicU64>)) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let received = Arc::new(AtomicU64::new(0));
        begin(received.clone()).await;
        tokio::time::sleep(WARM_UP).await;
        let (start, before) = (Instant::now(), received.load(Ordering::Relaxed));
        tokio::time::sleep(MEASURE).await;
        let bytes = received.load(Ordering::Relaxed) - before;
        let speed = bytes as f64 * 8.0 / start.elapsed().as_secs_f64() / 1e9;
        println!("{name:28} {speed:6.2}");
    });
    runtime.shutdown_timeout(Duration::from_millis(100));
}

fn full_track_name() -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["bench"]), "bulk")
}

// --- With MOQT

async fn with_moqt(kind: Kind, clients: usize, size: usize, received: Arc<AtomicU64>) {
    let certificate = Certificate::new();
    let server = certificate.server(kind, runtime());
    let remote = server.local_addr().unwrap();
    tokio::spawn(async move {
        while let Some(connection) = poll_fn(|cx| server.poll_accept(cx)).await {
            tokio::spawn(async move {
                let session = MoQSession::accept(runtime(), connection, Config::default()).await?;
                publish(session, size).await
            });
        }
    });
    let mut sessions = Vec::new();
    for _ in 0..clients {
        let client = certificate.client(kind, runtime(), Version::Draft22);
        let uri = format!("moqt://{remote}");
        let session = MoQSession::connect(runtime(), &*client, remote, &uri, Config::default());
        sessions.push(session.await.unwrap());
    }
    for session in sessions {
        let received = received.clone();
        tokio::spawn(async move {
            let request = SubscribeRequest::new(full_track_name());
            let mut subscription = session.subscribe(request).await?;
            while let Some(item) = subscription.next().await? {
                if let TrackItem::ObjectPayload { payload, .. } = item {
                    received.fetch_add(payload.len() as u64, Ordering::Relaxed);
                }
            }
            Ok::<_, Error>(())
        });
    }
}

async fn publish(session: MoQSession, size: usize) -> Result<(), Error> {
    let Some(Request::Subscribe(request)) = session.next_request().await? else {
        return Ok(());
    };
    let mut track = request.accept(SubscribeOk::default())?;
    let payload = Bytes::from(vec![7; size]);
    for group in 0.. {
        let options = BeginSubgroupOptions::default();
        let stream = track.begin_subgroup(group, SubgroupIdFormat::Zero, None, options);
        let mut stream = stream.await?;
        let mut header = ObjectHeader::new(group, 0);
        header.subgroup = Some(0);
        stream.object(header, payload.clone()).await?;
        stream.end_of_subgroup()?;
    }
    Ok(())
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
