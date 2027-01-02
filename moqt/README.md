<h1 align="center">
 <a href="https://moq.rs"><img src="https://raw.githubusercontent.com/moq-rs/moq-rs.github.io/master/res/moq-rs.png" alt="moq.rs"></a>
 <br>
</h1>
<p align="center">
 <a href="https://github.com/moq-rs/moq/actions">
  <img src="https://github.com/moq-rs/moq/workflows/cargo/badge.svg" alt="Build status">
 </a>
 <a href="https://deps.rs/repo/github/moq-rs/moq">
  <img src="https://deps.rs/repo/github/moq-rs/moq/status.svg" alt="Dependency status">
 </a>
 <a href="https://crates.io/crates/moqt">
  <img src="https://img.shields.io/crates/v/moqt.svg" alt="crates.io">
 </a>
 <a href="https://docs.rs/moqt">
  <img src="https://docs.rs/moqt/badge.svg" alt="Documentation">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Transport
</p>

`moqt` is an async library for [Media over QUIC Transport][draft] (MOQT), drafts 18 and 22. It publishes and
subscribes to live media, or to any other data, over QUIC and WebTransport.

- **One type for a session,** `MoQTSession`, for clients and servers. Both sides can publish and subscribe.
  It has handles for applications, and [a mode without them](#for-a-relay) for relays.
- **Any runtime.** `tokio` and `smol` are ready to use, and others need one trait.
- **Four transports:** QUIC and WebTransport, each on `quinn` or on Cloudflare's `quiche`. WebTransport and
  native QUIC can share a port.
- **Safe to cancel.** Any future can be dropped at any time, so all of them can be in a `select!`. A
  write that was dropped before it was ready has written nothing, and with a permit, the data stays
  with the caller while it waits.
- **Limits everywhere.** Writing waits for room, and a track that nobody reads does not hold up the
  others.
- **Tested against others:** [Google's QUICHE and Meta's moxygen][interop].

The protocol itself is in [`moqp`](https://crates.io/crates/moqp), without I/O, and here as `moqt::proto`.

## Installation

```toml
[dependencies]
moqt = "0.2"
tokio = { version = "1", features = ["full"] }
```

## A client

This program subscribes to the track of the
[date server](https://github.com/moq-rs/moq/tree/master/moqx#the-time) and prints its objects. It trusts the
certificate in `cert.pem`, and nothing else.

```rust,no_run
use std::error::Error;
use std::sync::Arc;

use moqt::proto::Version;
use moqt::proto::message::SubscribeRequest;
use moqt::proto::object::ReceivedItem;
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::transport::quic::quinn::{QuinnTransport, client_config, rustls, transport_config};
use moqt::{Config, MoQTSession, TokioRuntime};
use rustls::pki_types::{CertificateDer, pem::PemObject};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // The transport: QUIC, from any free port.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file("cert.pem")?)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let quic = client_config(tls, Version::ALL, transport_config())?;
    let runtime = Arc::new(TokioRuntime);
    let transport = QuinnTransport::client(runtime.clone(), "127.0.0.1:0".parse()?, quic)?;

    // The session.
    let (addr, uri) = ("127.0.0.1:9667".parse()?, "moqt://localhost:9667");
    let session = MoQTSession::connect(runtime, &transport, addr, uri, Config::default()).await?;

    // The track.
    let track = FullTrackName::new(TrackNamespace::new(["moq-date"]), "date");
    let mut subscription = session.subscribe(SubscribeRequest::new(track)).await?;
    while let Some(item) = subscription.next_object().await? {
        if let ReceivedItem::Object(object) = item {
            println!("{}", String::from_utf8_lossy(&object.payload));
        }
    }
    session.close().await;
    Ok(())
}
```

## A server

Each connection has a session of its own, in a task of its own. The requests of the client come out of
`next_request`, and wait for an answer:

```rust,no_run
use std::sync::Arc;

use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode};
use moqt::proto::message::{PublishDone, RequestError, SubscribeOk};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat};
use moqt::{Config, Error, MoQTSession, Request, Runtime, TrackPublisher, Transport};

async fn serve(runtime: Arc<dyn Runtime>, transport: &dyn Transport) {
    while let Some(connection) = transport.accept().await {
        let session = MoQTSession::accept(runtime.clone(), connection, Config::default());
        runtime.spawn(Box::pin(async {
            if let Err(error) = serve_session(session.await).await {
                eprintln!("a session has ended: {error}");
            }
        }));
    }
}

async fn serve_session(session: Result<MoQTSession, Error>) -> Result<(), Error> {
    let session = session?;
    while let Some(request) = session.next_request().await? {
        match request {
            Request::Subscribe(request) => {
                publish(request.accept(SubscribeOk::default())?).await?;
            }
            other => other.reject(RequestError::new(RequestErrorCode::NOT_SUPPORTED, ""))?,
        }
    }
    Ok(())
}

/// Sends one group with one object, and ends the track.
async fn publish(mut track: TrackPublisher) -> Result<(), Error> {
    let options = BeginSubgroupOptions::default();
    let mut stream = track.begin_subgroup(0, SubgroupIdFormat::Zero, None, options).await?;
    let header = ObjectHeader::new(0, 0).with_subgroup(0);
    stream.object(header, "hello".into()).await?;
    stream.end_of_subgroup()?;
    track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))
}
```

The transport of a server is `QuinnTransport::server` with a `server_config`, or one of the
[others](#features).

## What a session can do

| Method | What it gives |
| --- | --- |
| `subscribe`, `publish` | a handle for the objects of a track, to read or to write |
| `fetch` | objects of the past |
| `track_status` | what the publisher knows of a track |
| `publish_namespace`, `subscribe_namespace` | says which namespaces we have, or asks for them |
| `subscribe_tracks` | the peer offers all tracks of a namespace, also new ones |
| `next_request` | what the peer wants, to be accepted or rejected |
| `goaway`, `drain`, `close` | ways to end the session |
| `is_closed` | whether it has ended |

Whoever drops a handle ends what it stands for: a subscription is cancelled, a request is refused, a
stream is reset.

Two things can come from the peer while a request is open, and each has a receiver of its own. So one task
can wait for them beside the data, in a `select!`, or another task can have them:

| Method of a handle | What its receiver gives |
| --- | --- |
| `take_updates` | changes that the peer asks for, each to be accepted or rejected |
| `take_notices` | that the request should move somewhere else, and that the publisher has changed it |

Keep the receiver of the updates as long as the handle, and read from it: without it, the session refuses
all updates, and one that waits can hold up the rest of its request.

No method has a time limit of its own. Put a deadline of your runtime around the future, such as
`tokio::time::timeout`: a `connect` that is dropped ends its connection, and a request is cancelled. The
[documentation](https://docs.rs/moqt/latest/moqt/#deadlines) says how long each of them can take.

## For a relay

A relay passes messages on, and handles would only be in its way. `MoQTSession<Relay>` has none: each message
and each piece of data comes out of `next`, and goes in with `handle_event` and `handle_write`. The relay picks
the request IDs of its own requests. All of this does not wait, except `next`:

```rust,no_run
use std::sync::Arc;

use moqt::mode::Relay;
use moqt::{Config, Connection, Error, MoQTSession, Runtime, SessionOutput};

async fn relay(runtime: Arc<dyn Runtime>, connection: Box<dyn Connection>) -> Result<(), Error> {
    let session = MoQTSession::<Relay>::accept(runtime, connection, Config::default()).await?;
    while let Some(output) = session.next().await? {
        match output {
            SessionOutput::Event(event) => println!("{event:?}"), // For example a SUBSCRIBE.
            SessionOutput::Data(data) => println!("{data:?}"),
            _ => {} // There is room again.
        }
    }
    Ok(())
}
```

The mode is a part of the type, so a method of the other mode does not compile. What a relay does with the
messages is in [`moqr`](https://crates.io/crates/moqr).

## Only a part of a track

A Location Filter says where a subscription begins and ends, and a fill brings what was there before.
At draft 22, range filters select single objects: by Subgroup ID, Object ID, priority or property. The
publisher sends only those that pass:

```rust,no_run
use std::iter::once;

use moqt::proto::filter::{LocationFilter, RangeFilter};
use moqt::proto::message::SubscribeRequest;
use moqt::proto::parameter::SubscribeParameters;
use moqt::proto::track::FullTrackName;
use moqt::{Error, MoQTSession, SubscriptionHandle};

/// The first object of each group, from now on.
async fn thumbnails(session: &MoQTSession, track: FullTrackName) -> Result<SubscriptionHandle, Error> {
    let params = SubscribeParameters::default()
        .with_filter(LocationFilter::NextObject)
        .with_range_filters(vec![RangeFilter::object_id(0, once(0..=0))?]);
    session.subscribe(SubscribeRequest::new(track).with_params(params)).await
}
```

They are parameters like all others: in SUBSCRIBE, FETCH, SUBSCRIBE_TRACKS, and in an update of a
subscription. If the peer does not take filters, the call returns an error at once, and the session goes
on.

## Features

| Feature | Default | What it adds |
| --- | --- | --- |
| `runtime-tokio` | yes | `TokioRuntime` |
| `runtime-smol` | | `SmolRuntime` |
| `transport-quinn` | yes | `QuinnTransport`: QUIC on `quinn` |
| `web-transport-quinn` | yes | `QuinnWebTransport`: WebTransport on `quinn`. Includes `transport-quinn` |
| `transport-quiche` | | `QuicheTransport`: QUIC on Cloudflare's `quiche` |
| `web-transport-quiche` | | `QuicheWebTransport`: WebTransport on `quiche`. Includes `transport-quiche` |

Every runtime works with every transport. The two on `quiche` build BoringSSL, so they need `cmake` and a
C++ compiler. For `smol` in place of `tokio`:

```toml
[dependencies]
moqt = { version = "0.2", default-features = false, features = ["runtime-smol", "transport-quinn"] }
```

For another runtime or transport, implement the trait `Runtime` or `Transport`.

## WebTransport

A session over WebTransport is the same, and so is its URI, `moqt://host:port/path`. Only the transport is
another one. A server for WebTransport can take native QUIC on the same port: the client says in the
handshake what it wants.

HTTP/3 and WebTransport are a layer of `moqt` itself, without I/O. It also works on a QUIC transport of
yours, one with the traits `QuicTransport` and `QuicConnection`. It has one session per connection, and serves
nothing else over HTTP/3.

## Performance

MOQT costs little next to QUIC: over loopback, plain `quinn` is at most about a tenth faster. What a
server with many clients can send depends mostly on how the system takes packets. macOS takes them one by
one, and there a runtime with one or two threads sends more than one with a thread for each processor.
To measure it on your computer:

```bash
cargo bench -p moqt --bench throughput
```

`TOKIO_WORKER_THREADS` sets the number of threads. With `-- --half-of FILE`, where the file has the output
of such a run, it sends half as much and reports the latency.

## MoQ X Apps

| Program | What it shows |
| --- | --- |
| [`moq_date_server`](https://github.com/moq-rs/moq/tree/master/moqx/bin/date/moq_date_server.rs) | publishes a track, as a server or to a relay |
| [`moq_text_client`](https://github.com/moq-rs/moq/tree/master/moqx/bin/text/moq_text_client.rs) | subscribes to a track |
| [`chat_client`](https://github.com/moq-rs/moq/tree/master/moqx/bin/chat/client.rs) | several peers that publish and subscribe |
| [`moq_relay_server`](https://github.com/moq-rs/moq/tree/master/moqx/bin/relay/moq_relay_server.rs) | stands between them, with [`moqr`](https://crates.io/crates/moqr) |
| [`moq_interop_client`](https://github.com/moq-rs/moq/tree/master/moqx/bin/interop/moq_interop_client.rs) | tests a relay and reports TAP 14 results |

[How to run them](https://github.com/moq-rs/moq/tree/master/moqx)

## Documentation

- [API documentation](https://docs.rs/moqt), with a guide
- [Conformance table](https://github.com/moq-rs/moq/blob/master/docs/conformance.md): the rules of both
  drafts, and the tests that show them
- [Interop tests][interop]

## Minimum supported Rust version

Rust 1.89.

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/moq-rs/moq/blob/master/LICENSE-APACHE)
or [MIT license](https://github.com/moq-rs/moq/blob/master/LICENSE-MIT) at your option.

[draft]: https://www.ietf.org/archive/id/draft-ietf-moq-transport-22.txt
[interop]: https://github.com/moq-rs/moq/tree/master/interop
