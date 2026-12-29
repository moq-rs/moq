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

- **An async runtime**, like `tokio` or `smol`. Included: `tokio` (feature `runtime-tokio`).
- **A transport**, like QUIC or WebTransport. Included: QUIC on `quinn-proto` (feature
  `transport-quinn`). WebTransport is planned.

