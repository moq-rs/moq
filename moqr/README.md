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
 <a href="https://crates.io/crates/moqr">
  <img src="https://img.shields.io/crates/v/moqr.svg">
 </a>
 <a href="https://docs.rs/moqr">
  <img src="https://docs.rs/moqr/badge.svg">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Relay
</p>


`MoQRelay` takes each track once from its publisher and gives it to many subscribers, each with its
own filter, priority and pace. Publishers and subscribers may use different drafts, 18 or 22.

- Subscribers find a publisher by its namespaces, and may wait for one.
- Each new subscriber can have the past of a track, from the cache or from the publisher.
- A slow subscriber holds up nobody. When too much waits for it, it gives up its oldest streams.
- All memory has a limit, in `RelaySettings` and `CacheSettings`.

It is Sans-IO: no sockets, no tasks and no clock. The sessions come from
[`moqp`](https://crates.io/crates/moqp), or from [`moqt`](https://crates.io/crates/moqt) as
`MoQRelaySession`.

[`moq_relay_server`](https://github.com/moq-rs/moq/tree/master/examples/examples/relay/moq_relay_server.rs)
is a complete program, for QUIC and WebTransport on one port:

    cargo run -p examples --example moq_relay_server -- --cert cert.pem --key key.pem
