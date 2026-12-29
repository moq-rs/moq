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
 <a href="https://crates.io/crates/moqp">
  <img src="https://img.shields.io/crates/v/moqp.svg">
 </a>
 <a href="https://docs.rs/moqp">
  <img src="https://docs.rs/moqp/badge.svg">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Protocol
</p>

`moqp` is the Sans-IO implementation of the MoQ Transport protocol, drafts 18 and 22:
types, codec and session. It opens no socket, reads no clock and needs no async runtime.

Applications that want a connection use [`moqt`](https://crates.io/crates/moqt), the async
layer on top of it.

