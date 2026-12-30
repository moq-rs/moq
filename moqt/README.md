<h1 align="center">
 <a href="https://moq.rs"><img src="https://raw.githubusercontent.com/moq-rs/moq-rs.github.io/master/res/moq-rs.png" alt="moq.rs"></a>
 <br>
</h1>
<p align="center">
 <a href="https://github.com/moq-rs/moq/actions">
  <img src="https://github.com/moq-rs/moq/workflows/cargo/badge.svg">
 </a>
 <a href="https://deps.rs/repo/github/moq-rs/moq">
  <img src="https://deps.rs/repo/github/moq-rs/moq/status.svg">
 </a>
 <a href="https://crates.io/crates/moqt">
  <img src="https://img.shields.io/crates/v/moqt.svg">
 </a>
 <a href="https://docs.rs/moqt">
  <img src="https://docs.rs/moqt/badge.svg">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Transport
</p>

`moqt` is the async layer of MoQ Transport, for drafts 18 and 22. It connects the Sans-IO protocol in
[`moqp`](https://crates.io/crates/moqp) with two things, each behind a trait:

- **An async runtime**, like `tokio` or `smol`. The trait and both implementations are
  those of `quinn`.
- **A transport**, like QUIC or WebTransport, on `quinn` or on Cloudflare's `quiche`.

## A session

There is one type for a session, `MoQSession`, for clients and servers. `connect` and
`accept` make one, and then both sides can publish and subscribe. A task in the background
does the work, so an application only awaits what it wants, in as many tasks as it likes:

```rust,no_run
use std::net::SocketAddr;
use std::sync::Arc;

use moqt::proto::{FullTrackName, SubscribeRequest, TrackItem, TrackNamespace};
use moqt::{Config, Error, MoQSession, Runtime, Transport};

async fn watch(
    runtime: Arc<dyn Runtime>,
    transport: &dyn Transport,
    addr: SocketAddr,
) -> Result<(), Error> {
    let uri = "moqt://relay.example.com:4433/live";
    let config = Config::default();
    let session = MoQSession::connect(runtime, transport, addr, uri, config).await?;
    let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
    let mut subscription = session.subscribe(SubscribeRequest::new(track)).await?;
    while let Some(item) = subscription.next().await? {
        if let TrackItem::ObjectPayload { payload, .. } = item {
            println!("{} bytes", payload.len());
        }
    }
    session.close().await;
    Ok(())
}
```

Each connection of a server has a session of its own, and any number of them run at once:

```rust,no_run
use std::sync::Arc;

use moqt::proto::{RequestError, RequestErrorCode, SubscribeOk};
use moqt::{Config, Error, MoQSession, Request, Runtime, TrackPublisher, Transport};

async fn serve(runtime: Arc<dyn Runtime>, transport: &dyn Transport) {
    while let Some(connection) = transport.accept().await {
        let session = MoQSession::accept(runtime.clone(), connection, Config::default());
        runtime.spawn(Box::pin(async {
            if let Err(error) = serve_session(session.await).await {
                eprintln!("a session has ended: {error}");
            }
        }));
    }
}

async fn serve_session(session: Result<MoQSession, Error>) -> Result<(), Error> {
    let session = session?;
    while let Some(request) = session.next_request().await? {
        match request {
            Request::Subscribe(request) => publish(request.accept(SubscribeOk::default())?).await?,
            other => other.reject(RequestError::new(RequestErrorCode::NOT_SUPPORTED, ""))?,
        }
    }
    Ok(())
}
# async fn publish(_: TrackPublisher) -> Result<(), Error> { Ok(()) }
```

| Method | What it gives |
| --- | --- |
| `subscribe`, `publish` | a handle for the objects of a track, to read or to write |
| `fetch` | objects of the past |
| `track_status` | what the publisher knows of a track |
| `publish_namespace`, `subscribe_namespace` | says which namespaces we have, or asks for them |
| `subscribe_tracks` | the peer offers all tracks of a namespace, also new ones |
| `next_request` | what the peer wants, to be accepted or rejected |
| `goaway`, `drain`, `close` | ways to end the session |

Whoever drops a handle ends what it stands for. A future that is dropped loses nothing, so all of them
can be in a `select!`. `MoQRelaySession` is a session for a relay, like the one of
[`moqr`](https://crates.io/crates/moqr).

## Only a part of a track

A Location Filter says where a subscription begins and ends, and a fill brings what was there before.
At draft 22, range filters select single objects: by Subgroup ID, Object ID, priority or property. The
publisher sends only those that pass:

```rust,no_run
use std::iter::once;

use moqt::proto::{FullTrackName, LocationFilter, RangeFilter, SubscribeRequest};
use moqt::{Error, MoQSession, SubscriptionHandle};

/// The first object of each group, from now on.
async fn thumbnails(session: &MoQSession, track: FullTrackName) -> Result<SubscriptionHandle, Error> {
    let mut request = SubscribeRequest::new(track);
    request.params.filter = Some(LocationFilter::NextObject);
    request.params.range_filters = vec![RangeFilter::object_id(0, once(0..=0))?];
    session.subscribe(request).await
}
```

They are parameters like all others: in SUBSCRIBE, FETCH, SUBSCRIBE_TRACKS, and in an update of a
subscription. A peer has to say that it takes them. If it has not, the call returns an error at once, and
the session goes on.

## Features

| Feature | Default | What it adds |
| --- | --- | --- |
| `runtime-tokio` | yes | `TokioRuntime` |
| `runtime-smol` | | `SmolRuntime` |
| `transport-quinn` | yes | `QuinnTransport`, QUIC on `quinn` |
| `web-transport-quinn` | yes | `QuinnWebTransport`. It has `transport-quinn` in it |
| `transport-quiche` | | `QuicheTransport`, QUIC on Cloudflare's `quiche` |
| `web-transport-quiche` | | `QuicheWebTransport`. It has `transport-quiche` in it |

The two on `quiche` build BoringSSL, so they need `cmake` and a C++ compiler. All of them use the same
`Runtime` for their tasks, sockets and timers.

## WebTransport

A session is the same over WebTransport, also its URI, `moqt://host:port/path`. A server for
WebTransport can take native QUIC on the same port: the client says in the handshake what it wants.

HTTP/3 and WebTransport are a layer of `moqt` itself, without I/O, which needs only the streams and
datagrams of a connection. So it also works on a QUIC transport of yours, one with the traits
`QuicTransport` and `QuicConnection`. It opens one session per connection, and serves nothing else
over HTTP/3.

## Speed

MOQT costs little next to QUIC: over loopback, plain `quinn` is at most about a tenth faster. What a
server with many clients can send depends mostly on how the system takes packets. macOS takes them one by
one, and there a runtime with one or two threads sends more than one with a thread for each processor,
since these get in each other's way at the socket. `cargo bench -p moqt --bench throughput` measures it on
your computer, and `TOKIO_WORKER_THREADS` sets the number of threads for it.

## Complete programs

| Program | What it shows |
| --- | --- |
| [`moq_date_server`](https://github.com/moq-rs/moq/tree/master/examples/examples/date/moq_date_server.rs) | publishes a track, as a server or to a relay |
| [`moq_text_client`](https://github.com/moq-rs/moq/tree/master/examples/examples/text/moq_text_client.rs) | subscribes to a track |
| [`chat_client`](https://github.com/moq-rs/moq/tree/master/examples/examples/chat/client.rs) | several peers that publish and subscribe |
| [`moq_relay_server`](https://github.com/moq-rs/moq/tree/master/examples/examples/relay/moq_relay_server.rs) | stands between them |

[How to run them](https://github.com/moq-rs/moq/tree/master/examples)
