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

| Crate | What it is |
| --- | --- |
| [`moqp`](moqp) | The Sans-IO implementation of MoQ Protocol |
| [`moqt`](moqt) | The async implementation of MoQ Transport |
| [`moqr`](moqr) | The relay |

So far, `moqt` comes with `tokio` and `smol` runtimes, both from `quinn`, and with two transports,
`QUIC` and `WebTransport`, each on `quinn` or on Cloudflare's `quiche`.
