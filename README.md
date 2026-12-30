<h1 align="center">
 <a href="https://moq.rs"><img src="https://raw.githubusercontent.com/moq-rs/moq-rs.github.io/master/res/moq-rs.png" alt="moq.rs"></a>
 <br>
</h1>
<p align="center">
 <a href="https://github.com/moq-rs/moq/actions">
  <img src="https://github.com/moq-rs/moq/workflows/cargo/badge.svg">
 </a>
 <a href="https://codecov.io/gh/moq-rs/moq">
  <img src="https://codecov.io/gh/moq-rs/moq/graph/badge.svg?token=C8PHISLUZF">
 </a>
 <a href="https://deps.rs/repo/github/moq-rs/moq">
  <img src="https://deps.rs/repo/github/moq-rs/moq/status.svg">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC in Rust!
</p>
<p align="center">
    <img src="https://raw.githubusercontent.com/moq-rs/moq/master/resources/uncheck.png">MoQ-Relay &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;<a href="https://crates.io/crates/moqr"><img src="https://img.shields.io/crates/v/moqr.svg"></a>
    <br>
    <img src="https://raw.githubusercontent.com/moq-rs/moq/master/resources/uncheck.png">MoQ-Transport &nbsp;&nbsp;&nbsp;<a href="https://crates.io/crates/moqt"><img src="https://img.shields.io/crates/v/moqt.svg"></a>
    <br>
    <img src="https://raw.githubusercontent.com/moq-rs/moq/master/resources/uncheck.png">MoQ-Protocol &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;<a href="https://crates.io/crates/moqp"><img src="https://img.shields.io/crates/v/moqp.svg"></a>
</p>

This is Media over QUIC Transport (MOQT) in Rust: a protocol core without I/O, an async layer for
applications, and a relay. It speaks drafts
[18](docs/rfc/draft-ietf-moq-transport-18.txt) and [22](docs/rfc/draft-ietf-moq-transport-22.txt) of
`draft-ietf-moq-transport`, over QUIC and over WebTransport.

It is young, and its version says so: 0.0.1. The interfaces may still change.

## Crates

| Crate | What it is |
| --- | --- |
| [`moqp`](moqp) | The protocol itself, as a Sans-IO library: types, codec and session. No sockets, no clock, no runtime |
| [`moqt`](moqt) | The async layer for applications: sessions on an async runtime and a transport |
| [`moqr`](moqr) | The relay: routing, forwarder and cache, without I/O as well |
| [`examples`](examples) | A date server, a text client, a chat and a relay, ready to run |
| [`interop`](interop) | Tests against Google's QUICHE and Meta's moxygen |

An application needs only `moqt`, which has `moqp` as `moqt::proto`. The names in `reserved` are for
later, and those crates are empty.

```text
        your application          your relay
               |                      |
             moqt  <------------->  moqr
               |                      |
               +-------> moqp <-------+
               |
   runtime: tokio, smol
   transport: QUIC or WebTransport, on quinn or on Cloudflare's quiche
```

## Try it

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
cargo run -p examples --example moq_relay_server -- --cert cert.pem --key key.pem
```

```bash
cargo run -p examples --example moq_date_server -- --relay-url moqt://localhost:9668/moq-relay --ca cert.pem
```

```bash
cargo run -p examples --example moq_text_client -- --connect-url moqt://localhost:9668/moq-relay --ca cert.pem
```

It prints one number each second. [`examples`](examples) has more, among them a chat.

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

Not there yet: the token cache, 0-RTT, and session migration. [docs/conformance.md](docs/conformance.md)
lists the rules of both drafts, and for each one the test that shows it.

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

## Tests

```bash
cargo test
```

This runs the core with thousands of random orders of events, and sessions of `moqt` over real sockets
and over a simulated network. Two features need a C++ compiler and `cmake`, for BoringSSL:

```bash
cargo test -p moqt --features transport-quiche,web-transport-quiche,runtime-smol
```

The [interop tests](interop) run against other implementations, on all four transports. CI does all of
this for every pull request.

Two benchmarks show what it costs: the core by itself, and all transports over loopback next to plain
`quinn`. Both take a filter, for example `quinn/4` for four clients.

```bash
cargo bench -p moqp --bench session
```

```bash
cargo bench -p moqt --all-features --bench throughput
```

The oldest Rust that works is 1.89.

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), as you like.
