//! The relay for Media over QUIC Transport: forwarder, cache and routing.
//!
//! Without I/O, like `moqp`, on which it builds.

#![warn(rust_2018_idioms)]
#![deny(clippy::disallowed_methods)] // No clock is read here: see clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods))]
