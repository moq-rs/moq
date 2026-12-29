//! Media over QUIC Transport, drafts 18 and 22, without I/O.
//!
//! The core of the library: types, codec, session and traits. It implements
//! `sansio::Protocol`, reads no clock and knows no QUIC library. Applications
//! that want a connection use `moqt`, which has this crate as `moqt::proto`.

#![warn(rust_2018_idioms)]
#![deny(clippy::disallowed_methods)] // No clock is read here: see clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![allow(dead_code)]
