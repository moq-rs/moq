<h1 align="center">
 <a href="https://moq.rs"><img src="https://raw.githubusercontent.com/moq-rs/moq-rs.github.io/master/res/moq-rs.png" alt="moq.rs"></a>
 <br>
</h1>
<p align="center">
 <a href="https://github.com/moq-rs/moq/actions">
  <img src="https://github.com/moq-rs/moq/workflows/cargo/badge.svg" alt="Build status">
 </a>
 <a href="https://github.com/moq-rs/moq/actions/workflows/interop.yml"><img src="https://github.com/moq-rs/moq/actions/workflows/interop.yml/badge.svg?branch=master" alt="interop"></a>
 <a href="https://codecov.io/gh/moq-rs/moq">
  <img src="https://codecov.io/gh/moq-rs/moq/graph/badge.svg?token=C8PHISLUZF" alt="Code coverage">
 </a>
 <a href="https://deps.rs/repo/github/moq-rs/moq">
  <img src="https://deps.rs/repo/github/moq-rs/moq/status.svg" alt="Dependency status">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC in Rust!
</p>
<p align="center">
    <img src="https://raw.githubusercontent.com/moq-rs/moq/master/resources/check.png">MoQ-X Apps &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;<a href="https://crates.io/crates/moqx"><img src="https://img.shields.io/crates/v/moqx.svg" alt="moqx"></a>
    <br>
    <img src="https://raw.githubusercontent.com/moq-rs/moq/master/resources/check.png">MoQ-Transport &nbsp;&nbsp;&nbsp;<a href="https://crates.io/crates/moqt"><img src="https://img.shields.io/crates/v/moqt.svg"></a>
    <br>
    <img src="https://raw.githubusercontent.com/moq-rs/moq/master/resources/check.png">MoQ-Relay &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;<a href="https://crates.io/crates/moqr"><img src="https://img.shields.io/crates/v/moqr.svg"></a>
    <br>
    <img src="https://raw.githubusercontent.com/moq-rs/moq/master/resources/check.png">MoQ-Protocol &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;<a href="https://crates.io/crates/moqp"><img src="https://img.shields.io/crates/v/moqp.svg"></a>
</p>

A Rust implementation of [Media over QUIC Transport][draft] (MOQT), the protocol of the IETF to publish and to
subscribe to live media over QUIC and WebTransport. It has a protocol core without I/O, an async library for
applications, and a relay.

- **Drafts [18](docs/rfc/draft-ietf-moq-transport-18.txt) and
  [22](docs/rfc/draft-ietf-moq-transport-22.txt)** of `draft-ietf-moq-transport`, with one interface for both
- **QUIC and WebTransport,** each on `quinn` or on `quiche`
- **`tokio`, `smol`,** or a runtime of yours
- **A relay with a cache,** for peers at different drafts and on different transports
- **Interop tests** against Google's QUICHE and Meta's moxygen, for every pull request

## Crates

| Crate | What it is | |
| --- | --- | --- |
| [`moqx`](moqx) | **MoQ X Apps.** Command-line applications and shared utilities | [docs](https://docs.rs/moqx) |
| [`moqt`](moqt) | **For applications:** Async library for client and server sessions over QUIC and WebTransport. | [docs](https://docs.rs/moqt) |
| [`moqr`](moqr) | **For relays.** Routing, forwarder and cache, as a Sans-IO library | [docs](https://docs.rs/moqr) |
| [`moqp`](moqp) | **The protocol.** Types, codec and session, as a Sans-IO library | [docs](https://docs.rs/moqp) |

[MoQ X Apps](moqx) has a date server, a text client, a chat, a relay and an
[interop client](moqx#interop-client) for testing relays.
[`interop`](interop) has the tests against other implementations, and those of the relay. The names in `reserved` are for later.

```text
                      MoQ X Apps
           publishers, subscribers, relays
               +<------- moqx ------->+
               |                      |
             moqt                   moqr
               |                      |
               +-------> moqp <-------+
               |
               v
   runtime: tokio, smol, or your own
   transport: QUIC or WebTransport on quinn or quiche, or your own
```

## Quick start

An application needs only `moqt`:

```toml
[dependencies]
moqt = "0.2"
```

To subscribe to a track, and to print the size of each object:

```rust
let session = MoQTSession::connect(runtime, &transport, addr, uri, Config::default()).await?;

let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
let mut subscription = session.subscribe(SubscribeRequest::new(track)).await?;
while let Some(item) = subscription.next_object().await? {
    if let ReceivedItem::Object(object) = item {
        println!("group {}: {} bytes", object.header.group, object.payload.len());
    }
}
```

The README of [`moqt`](moqt#a-client) has the whole program, and a server.

## Try it

Build all five applications from the workspace with `cargo build -p moqx --bins`.
To install them locally, run `cargo install --path moqx`. The commands below
run directly from the workspace.

A server needs a certificate. This makes one for the own machine. It must not be the certificate of an
authority, which OpenSSL would make otherwise:

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 14 \
  -keyout key.pem -out cert.pem -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
  -addext "basicConstraints=critical,CA:FALSE"
```

Then a relay, somebody who publishes the time, and somebody who reads it, each in a terminal:

```bash
cargo run -p moqx --bin moq_relay_server -- --cert cert.pem --key key.pem
```

```bash
cargo run -p moqx --bin moq_date_server -- --relay-url moqt://localhost:9668/moq-relay --ca cert.pem
```

```bash
cargo run -p moqx --bin moq_text_client -- --connect-url moqt://localhost:9668/moq-relay --ca cert.pem
```

It prints one number each second. See the [chat walkthrough](moqx#the-chat) to publish and subscribe from the same app.

## What works

| | Draft 18 | Draft 22 |
| --- | --- | --- |
| Subscriptions, published tracks, REQUEST_UPDATE | yes | yes |
| Objects on streams and in datagrams, with priorities and properties | yes | yes |
| Delivery timeouts | yes | yes |
| FETCH, and the past of a track for a new subscriber | FETCH, joining FETCH | FETCH, fills |
| TRACK_STATUS, GOAWAY | yes | yes |
| Namespaces: PUBLISH_NAMESPACE, SUBSCRIBE_NAMESPACE, SUBSCRIBE_TRACKS | yes | yes |
| Range filters, for objects and for tracks | not in the draft | yes |
| Relay with a cache | yes | yes |

Not there yet: the token cache, 0-RTT, and session migration. The
[conformance table](docs/conformance.md) lists the rules of both drafts, and for each one the test that shows
it.

## Runtimes and transports

All are features of `moqt`. Those marked with * are on by default.

| Feature | What it adds |
| --- | --- |
| `runtime-tokio` * | `TokioRuntime` |
| `runtime-smol` | `SmolRuntime` |
| `transport-quinn` * | QUIC on `quinn` |
| `web-transport-quinn` * | WebTransport on `quinn`, with native QUIC on the same port |
| `transport-quiche` | QUIC on Cloudflare's `quiche` |
| `web-transport-quiche` | WebTransport on `quiche`, with native QUIC on the same port |

Every runtime works with every transport, and both sides of a connection may have different ones.
Another runtime or transport needs only the traits `Runtime` and `Transport`.

## Development

```bash
cargo test
```

This runs the core with thousands of random orders of events, and sessions of `moqt` over real sockets
and over a simulated network. The transports on `quiche` need a C++ compiler and `cmake`, for BoringSSL:

```bash
cargo test -p moqt --features transport-quiche,web-transport-quiche,runtime-smol
```

```bash
cargo test -p interop --features web-transport-quinn,web-transport-quiche,runtime-smol
```

The second command runs sessions through the relay, on every transport. The tests against other implementations are in
the same crate, [`interop`](interop), and need the programs of the others, which their scripts build. CI does all of
this for every pull request.

Three benchmarks show what it costs. The first two are the core by itself, and all transports over loopback next to
plain `quinn`. Both measure drafts 18 and 22, and take a filter, for example `draft22/quinn/4` for four clients,
and `--runs N` for several runs. The second one also measures the latency at a fixed rate, see its source. The third
one is a relay with live tracks and large FETCHes: how late the live objects are, and how long it keeps a thread.
The results that later versions are compared with are in [`docs/benchmarks`](docs/benchmarks).

```bash
cargo bench -p moqp --bench session
```

```bash
cargo bench -p moqt --all-features --bench throughput
```

```bash
cargo bench -p interop --bench relay
```

To read the documentation of all crates on your computer:

```bash
cargo doc --workspace --no-deps --open
```

## Minimum supported Rust version

Rust 1.89.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE)
or [MIT license](LICENSE-MIT) at your option.

[draft]: https://www.ietf.org/archive/id/draft-ietf-moq-transport-22.txt
