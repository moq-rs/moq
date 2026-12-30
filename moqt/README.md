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

`moqt` is the async layer of MoQ Transport. It connects the Sans-IO protocol in
[`moqp`](https://crates.io/crates/moqp) with two things, each behind a trait:

- **An async runtime**, like `tokio` or `smol`. The trait and both implementations are
  those of `quinn` (features `runtime-tokio` and `runtime-smol`).
- **A transport**, like QUIC or WebTransport. Included: QUIC on `quinn` (feature
  `transport-quinn`) and on Cloudflare's `quiche` (feature `transport-quiche`), and WebTransport
  on each of them (features `web-transport-quinn` and `web-transport-quiche`).

`runtime-tokio` and `web-transport-quinn` are on by default, and the latter has `transport-quinn` in
it. The two on `quiche` build BoringSSL, so they need `cmake` and a C++ compiler. All of them use the same `Runtime` for their tasks, sockets
and timers.

A session is the same over WebTransport, also its URI, `moqt://host:port/path`. A server for
WebTransport can take native QUIC on the same port: the client says in the handshake what it wants.
HTTP/3 and WebTransport are a layer of `moqt` itself, without I/O, which needs only the streams and
datagrams of a connection. So it also works on a QUIC transport of yours, one with the traits
`QuicTransport` and `QuicConnection`. It opens one session per connection, and serves nothing else
over HTTP/3.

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

[`moq_date_server`](../examples/examples/date/moq_date_server.rs) and
[`moq_text_client`](../examples/examples/text_client/moq_text_client.rs) are complete programs.
[`chat_client`](../examples/examples/chat/client.rs) shows several peers that publish and subscribe.
[`moq_relay_server`](../examples/examples/relay/moq_relay_server.rs) stands between them.
